//! The phone page: a static page anyone may load, and the `/v1/phone/` endpoints it reads and steers herds through with a paired device's token (`docs/protocol.md`, "The phone page").

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::http::Failure;
use super::socket::Hosts;
use super::trust::{Holder, Role, Trust};
use crate::herd_log::{Appended, HerdLog, LogError, Snapshot};
use crate::herd_state::mailboxes::{self, Asks};
use crate::host_loop::requests::{Awaited, LastPublishers, Request, Writer};
use crate::keeper::Roster;
use crate::shepherd_mail;

/// How long a state or answer asked to wait may hold its connection before answering as it stands.
const LONG_POLL: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(100);
/// The verbs a phone steers with; it never writes a host's stores.
const VERBS: [&str; 6] = [
    "tell",
    "feed",
    "pause",
    "resume",
    "shepherd_tell",
    "shepherd_withdraw",
];
const MAILBOX_SHOWN: usize = 30;
const REPORT_KINDS: [&str; 6] = ["done", "question", "note", "handoff", "gate", "land"];

pub struct Asset {
    pub content_type: &'static str,
    pub body: &'static str,
}

pub fn asset(path: &str) -> Option<Asset> {
    let (content_type, body) = match path {
        "/phone" => ("text/html; charset=utf-8", include_str!("phone/index.html")),
        "/phone.js" => (
            "text/javascript; charset=utf-8",
            include_str!("phone/phone.js"),
        ),
        "/phone.css" => ("text/css; charset=utf-8", include_str!("phone/phone.css")),
        _ => return None,
    };
    Some(Asset { content_type, body })
}

/// Every herd's view as `holder` may see it and their version; with `since` equal to the version now, waits up to [`LONG_POLL`] for a log to move.
pub fn state(
    log: &dyn HerdLog,
    publishers: &LastPublishers,
    trust: &Trust,
    holder: &Holder,
    since: Option<&str>,
) -> Result<Value, Failure> {
    let deadline = Instant::now() + LONG_POLL;
    let roster = match holder.role {
        Role::Owner => Some(Roster::of(trust).map_err(super::internal)?),
        Role::Operator => None,
    };
    let mut cursors = BTreeMap::new();
    let mut herds = vec![];
    for herd in log.herds().map_err(log_failure)? {
        let Snapshot { cursor, state } = log.snapshot(&herd).map_err(log_failure)?;
        cursors.insert(herd.clone(), cursor);
        if state.is_object() {
            let publisher = publishers.device(log, &herd).map_err(log_failure)?;
            let mut view = herd_view(&herd, &state, publisher.as_deref());
            if let Some(roster) = &roster {
                let definition = definition_of(&state);
                view["shepherd"] = json!(definition.as_ref().and_then(shepherd_of));
                view["keeper"] = keeper_of(definition.as_ref(), roster, holder);
                view["shepherd_messages"] = json!(shepherd_mail::latest_messages(&state));
                view["shepherd_replies"] = json!(shepherd_mail::latest_replies(&state));
            }
            herds.push(view);
        }
    }
    let version = serde_json::to_string(&cursors).unwrap_or_default();
    if since == Some(version.as_str()) {
        while Instant::now() < deadline && !moved(log, &cursors)? {
            thread::sleep(POLL);
        }
        if Instant::now() < deadline {
            return state(log, publishers, trust, holder, None);
        }
    }
    let now = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
    Ok(json!({"version": version, "now": now, "herds": herds}))
}

/// Whether a herd gained an event past `cursors` or a herd came or went; cheaper than a snapshot, which clones the fold.
fn moved(log: &dyn HerdLog, cursors: &BTreeMap<String, u64>) -> Result<bool, Failure> {
    let herds = log.herds().map_err(log_failure)?;
    if !herds.iter().eq(cursors.keys()) {
        return Ok(true);
    }
    for (herd, &cursor) in cursors {
        if !log
            .read_after(herd, cursor)
            .map_err(log_failure)?
            .is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A herd's definition; `None` when it has none that can be read, so no shepherd reads it.
fn definition_of(state: &Value) -> Option<toml::Table> {
    state["herd"]["definition"].as_str()?.parse().ok()
}

fn shepherd_of(definition: &toml::Table) -> Option<String> {
    let key = crate::herd::shepherd_in(definition)?;
    Some(crate::context::shepherd_named(key.as_deref()))
}

/// Whose devices may claim the herd's messages, as its runner tells it, and whether that is `holder`'s person.
fn keeper_of(definition: Option<&toml::Table>, roster: &Roster, holder: &Holder) -> Value {
    let setting = definition.and_then(|d| d.get("keeper"));
    match roster.acting_keeper(setting.and_then(toml::Value::as_str)) {
        Some(keeper) => json!({
            "id": keeper.id,
            "name": keeper.name,
            "mine": holder.person.as_ref() == Some(&keeper.id),
        }),
        None => Value::Null,
    }
}

/// What the page shows of one herd's fold: no herd file, prompt, mark or gate run, and nothing of a pane but its state.
/// A member's `host`, when its record names none, is its herd's publisher's device, or null on the authority's own machine.
fn herd_view(name: &str, state: &Value, herd_host: Option<&str>) -> Value {
    let definition: toml::Table = state["herd"]["definition"]
        .as_str()
        .and_then(|text| text.parse().ok())
        .unwrap_or_default();
    let queue = definition.get("queue").and_then(toml::Value::as_table);
    let templates: Vec<&str> = match queue.and_then(|q| q.get("templates")) {
        Some(toml::Value::Array(names)) => names.iter().filter_map(toml::Value::as_str).collect(),
        _ => queue
            .and_then(|q| q.get("template"))
            .and_then(toml::Value::as_str)
            .into_iter()
            .collect(),
    };
    let max = queue
        .and_then(|q| q.get("max"))
        .and_then(toml::Value::as_integer);

    let ledger = state["ledger"].as_object().cloned().unwrap_or_default();
    let mut members = vec![];
    let mut mailbox = vec![];
    for (member, record) in &ledger {
        let entries = state["mailboxes"][member]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let reports: Vec<&Value> = entries
            .iter()
            .filter(|e| REPORT_KINDS.contains(&e["kind"].as_str().unwrap_or_default()))
            .collect();
        mailbox.extend(reports.iter().map(
            |e| json!({"member": member, "at": e["at"], "kind": e["kind"], "text": e["text"]}),
        ));
        if record["retired"] == true {
            continue;
        }
        let mut question = mailboxes::cut_question(state, member).map(|(_, asked)| asked);
        for entry in &entries {
            match mailboxes::asks(entry) {
                Asks::Opens => question = Some(entry),
                Asks::Closes => question = None,
                Asks::Neither => {}
            }
        }
        members.push(json!({
            "name": member,
            "state": state["panes"][member],
            "host": record["host"].as_str().or(herd_host),
            "question": question.map(|asked| &asked["text"]),
            "question_id": question.map(|asked| &asked["at"]),
        }));
    }
    mailbox.sort_by(|a, b| b["at"].as_str().cmp(&a["at"].as_str()));
    mailbox.truncate(MAILBOX_SHOWN);
    json!({
        "name": name,
        "paused": state["paused"],
        "queue": {"templates": templates, "max": max},
        "members": members,
        "mailbox": mailbox,
    })
}

/// Appends the page's `{"write_id", "request"}` to `herd`'s log as a request from `holder`, as a socket write would be.
pub fn request(
    log: &dyn HerdLog,
    hosts: &Hosts,
    herd: &str,
    holder: &Holder,
    sent: &[u8],
) -> Result<Value, Failure> {
    let bad = |why: &str| Failure::new(400, "bad_message", why.to_string());
    let sent: Value = serde_json::from_slice(sent)
        .map_err(|_| bad("send {\"write_id\": …, \"request\": {\"verb\": …}}"))?;
    let (Some(write_id), Some(request)) = (sent["write_id"].as_str(), sent["request"].as_object())
    else {
        return Err(bad("send {\"write_id\": …, \"request\": {\"verb\": …}}"));
    };
    let verb = request
        .get("verb")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !VERBS.contains(&verb) {
        return Err(bad(&format!("the phone sends {}", VERBS.join(", "))));
    }
    if shepherd_mail::PHONE_VERBS.contains(&verb) {
        shepherd_mail::sender_allowed(holder).map_err(|why| Failure::new(403, "forbidden", why))?;
        Request::parse(&sent["request"]).map_err(|why| bad(why.trim_start_matches("refused: ")))?;
    }
    if request.contains_key("host") {
        return Err(bad(
            "the phone addresses its requests to the herd's host, never a host",
        ));
    }
    if write_id.starts_with("authority:") {
        return Err(Failure::new(
            400,
            "bad_write_id",
            "write IDs starting authority: belong to the authority",
        ));
    }
    if !log.herds().map_err(log_failure)?.iter().any(|h| h == herd) {
        return Err(Failure::new(
            404,
            "unknown_herd",
            format!("no herd {herd} on this authority"),
        ));
    }
    let mut body = Value::Object(request.clone());
    body["kind"] = json!("request");
    holder
        .stamp(&mut body)
        .map_err(|why| Failure::new(403, "forbidden", why))?;
    let writer = Writer::Device(holder.device.clone());
    if let Some(why) = writer.refused_as_publisher(write_id, "request") {
        return Err(Failure::new(403, "forbidden", why));
    }
    if let Some(refusal) = hosts
        .refusal(log, herd, write_id, &body)
        .map_err(log_failure)?
    {
        return Err(log_failure(refusal));
    }
    let (seq, duplicate) = match log.append(herd, write_id, body).map_err(log_failure)? {
        Appended::New(seq) => (seq, false),
        Appended::Duplicate(seq) => (seq, true),
    };
    Ok(json!({"seq": seq, "duplicate": duplicate}))
}

/// The answer the herd's host gave request `seq`, as its runner counts it, waiting up to [`LONG_POLL`] for it; `{"done": null}` if none came.
pub fn answer(
    log: &dyn HerdLog,
    publishers: &LastPublishers,
    herd: &str,
    seq: u64,
) -> Result<Value, Failure> {
    let deadline = Instant::now() + LONG_POLL;
    let published = publishers.history(log, herd).map_err(log_failure)?;
    let mut awaited = Awaited::new(seq, None, published);
    let mut read = seq;
    loop {
        let events = log.read_after(herd, read).map_err(log_failure)?;
        read = events.last().map_or(read, |last| last.seq);
        if let Some(done) = events.iter().find_map(|e| awaited.hear(e)) {
            return Ok(
                json!({"done": {"code": done.body["code"], "message": done.body["message"]}}),
            );
        }
        if Instant::now() >= deadline {
            return Ok(json!({"done": null}));
        }
        thread::sleep(POLL);
    }
}

fn log_failure(error: LogError) -> Failure {
    let status = match &error {
        LogError::UnknownHerd(_) => 404,
        LogError::BadHerdName(_) | LogError::CaseTwin { .. } | LogError::BadWriteId(_) => 400,
        LogError::QuotaExceeded { .. } => 403,
        LogError::RateLimited { .. } => 429,
        LogError::CursorAhead { .. }
        | LogError::CursorCompacted { .. }
        | LogError::HostNotConnected(_)
        | LogError::HostOutOfDate(_)
        | LogError::WriteIdReused(_) => 409,
        _ => 500,
    };
    Failure::new(status, error.code(), error.to_string())
}

/// The `https://<host>:<port>` a phone on the LAN reaches `serve` at, from the first address it listens on that isn't loopback; an unspecified one is named by `lan_ip`. `None` when only this machine can reach it.
pub fn phone_url(listen: &[SocketAddr], lan_ip: impl FnOnce() -> Option<IpAddr>) -> Option<String> {
    let first = *listen.iter().find(|addr| !addr.ip().is_loopback())?;
    let addr = match first.ip().is_unspecified() {
        true => SocketAddr::new(lan_ip()?, first.port()),
        false => first,
    };
    Some(format!("https://{addr}"))
}

/// The address this machine's default route leaves from. Connecting a UDP socket sends nothing.
pub fn lan_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// `text` as a terminal QR code, two modules per character row, light on dark.
pub fn qr(text: &str) -> anyhow::Result<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::new(text.as_bytes())?;
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build())
}

#[cfg(test)]
mod tests;
