//! One log socket: a snapshot or a follow, then writes, per `docs/protocol.md` ("The log socket").

use std::collections::BTreeMap;
use std::io;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rustls::{ServerConnection, StreamOwned};
use serde_json::{Value, json};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Message};
use tungstenite::{Error, WebSocket};

use super::Defines;
use super::client::PING;
use super::deadline::DeadlineStream;
use super::shown::published_by_device;
use super::trust::Holder;
use crate::herd_log::{Appended, Event, HerdLog, LogError};
use crate::herd_state;
use crate::host_loop::requests::{LastPublishers, Writer};

pub type Socket = WebSocket<StreamOwned<ServerConnection, DeadlineStream>>;

/// How long a read waits before the session polls the log for new events.
const POLL: Duration = Duration::from_millis(20);
/// How often an idle socket is pinged, and how long one may stay silent before it is dropped.
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENCE: Duration = Duration::from_secs(90);
/// How often a socket checks that its device is still paired.
const REVOKE_CHECK: Duration = Duration::from_millis(100);
/// How long a closed socket waits for its client to answer the close.
pub(super) const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// How long a device may publish a herd without following it as its host
/// before it reads as out of date: a host publishes before its first follow,
/// and reopens a follow a moment after `serve` restarts.
pub(super) const FOLLOW_GRACE: Duration = Duration::from_secs(30);
const REVOKED: u16 = 4401;
const INTERNAL: u16 = 1011;

/// Who holds the socket's device now, or `None` once the device is revoked.
pub type CurrentHolder<'a> = &'a dyn Fn() -> anyhow::Result<Option<Holder>>;

/// Which host labels a request may be addressed to in each herd: this
/// machine's own, and each device with a socket following the herd as its
/// host. Each device's link to a herd is kept once it drops, with when it
/// last changed, and every change is signalled.
pub struct Hosts {
    pub(super) label: Option<String>,
    pub(super) publishers: LastPublishers,
    defines: Defines,
    links: Mutex<Links>,
    changed: Condvar,
}

#[derive(Default)]
struct Links {
    by_device_and_herd: BTreeMap<(String, String), Link>,
    published: BTreeMap<(String, String), PublishedAt>,
    /// Counts changes and wakes, so a waiter sees one made while it wasn't waiting.
    changes: u64,
}

#[derive(Clone, Copy)]
struct Link {
    sockets: usize,
    since: SystemTime,
}

/// When a device's first and last events publishing a herd came, since this `serve` started.
#[derive(Clone, Copy)]
struct PublishedAt {
    first: SystemTime,
    last: SystemTime,
}

impl Hosts {
    pub fn new(label: Option<String>, defines: Defines) -> Self {
        Hosts {
            label,
            publishers: LastPublishers::default(),
            defines,
            links: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn is_own(&self, device: &str) -> bool {
        self.label.as_deref() == Some(device)
    }

    fn connected(&self, host: &str, herd: &str) -> bool {
        self.is_own(host)
            || self
                .link(host, herd)
                .is_some_and(|(connected, _)| connected)
    }

    /// Why `request`, written to `herd` as `write_id`, is refused: the herd
    /// has no log, or the host it would wait for, the one it is addressed to,
    /// else the device that publishes the herd, isn't connected. `None` when
    /// the write may land, or has.
    pub(super) fn refusal(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        write_id: &str,
        request: &Value,
    ) -> Result<Option<LogError>, LogError> {
        // A request may have been queued before its herd was deleted, and
        // would make it again (D557). Reading from the last cursor copies nothing.
        if let Err(unknown @ LogError::UnknownHerd(_)) = log.read_after(herd, u64::MAX) {
            return Ok(Some(unknown));
        }
        let host = match request["host"].as_str() {
            Some(host) => Some(host.to_string()),
            None => self.publishers.device(log, herd)?,
        };
        let unconnected =
            host.filter(|host| !self.connected(host, herd) && !landed(log, herd, write_id));
        Ok(unconnected.map(|host| match self.out_of_date(&host, herd) {
            true => LogError::HostOutOfDate(host),
            false => LogError::HostNotConnected(host),
        }))
    }

    /// Notes that `device` published `herd` at `at`.
    pub(super) fn published(&self, device: &str, herd: &str, at: SystemTime) {
        let key = (device.to_string(), herd.to_string());
        let mut links = self.links.lock().unwrap();
        let published = links.published.entry(key);
        published
            .or_insert(PublishedAt {
                first: at,
                last: at,
            })
            .last = at;
    }

    /// Whether `host` still published `herd` [`FOLLOW_GRACE`] after it first
    /// did but has never followed it as its host, as a `loopherd host` from
    /// before hosting follows (D420 item 5) does. No silence changes it.
    pub(super) fn out_of_date(&self, host: &str, herd: &str) -> bool {
        let key = (host.to_string(), herd.to_string());
        let links = self.links.lock().unwrap();
        !links.by_device_and_herd.contains_key(&key)
            && links.published.get(&key).is_some_and(|published| {
                let publishing = published.last.duration_since(published.first);
                publishing.unwrap_or_default() >= FOLLOW_GRACE
            })
    }

    /// Whether `host` follows `herd` as its host, and since when; `None`
    /// when it hasn't since this `serve` started.
    pub(super) fn link(&self, host: &str, herd: &str) -> Option<(bool, SystemTime)> {
        let key = (host.to_string(), herd.to_string());
        let links = self.links.lock().unwrap();
        let link = links.by_device_and_herd.get(&key);
        link.map(|link| (link.sockets > 0, link.since))
    }

    /// How many changes and wakes there have been, to pass to [`Hosts::wait_for_change`].
    pub(super) fn changes(&self) -> u64 {
        self.links.lock().unwrap().changes
    }

    /// Blocks until a link changes or a wake comes after `seen` [`Hosts::changes`],
    /// or `timeout` passes.
    pub(super) fn wait_for_change(&self, seen: u64, timeout: Duration) {
        let links = self.links.lock().unwrap();
        let _ = self
            .changed
            .wait_timeout_while(links, timeout, |links| links.changes == seen);
    }

    /// Wakes every [`Hosts::wait_for_change`].
    pub(super) fn wake(&self) {
        self.links.lock().unwrap().changes += 1;
        self.changed.notify_all();
    }

    fn follow(&self, device: &str, herd: &str) -> Following<'_> {
        let key = (device.to_string(), herd.to_string());
        self.relink(&key, 1);
        Following { hosts: self, key }
    }

    fn relink(&self, key: &(String, String), by: isize) {
        let mut links = self.links.lock().unwrap();
        let link = links.by_device_and_herd.entry(key.clone()).or_insert(Link {
            sockets: 0,
            since: SystemTime::now(),
        });
        let was = link.sockets > 0;
        link.sockets = link.sockets.saturating_add_signed(by);
        if was != (link.sockets > 0) {
            link.since = SystemTime::now();
            links.changes += 1;
            self.changed.notify_all();
        }
    }
}

/// One socket following a herd as a device's host, for as long as it lives.
struct Following<'a> {
    hosts: &'a Hosts,
    key: (String, String),
}

impl Drop for Following<'_> {
    fn drop(&mut self) {
        self.hosts.relink(&self.key, -1);
    }
}

/// `holder` is asked every [`REVOKE_CHECK`] and before each write lands; an error closes the socket, never keeps it open.
pub fn run(
    mut socket: Socket,
    herd: &str,
    log: &dyn HerdLog,
    holder: CurrentHolder,
    hosts: &Hosts,
) {
    let _ = socket.get_mut().get_mut().time_each_read(POLL);
    let mut session = Session {
        socket,
        herd,
        log,
        holder,
        hosts,
        hosting: None,
        published: Published::default(),
        follow: None,
        opened: false,
        heard: Instant::now(),
        pinged: Instant::now(),
        checked: Instant::now(),
    };
    let end = session.run();
    if let Some(code) = end {
        let _ = session.socket.close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "".into(),
        }));
        session.hosting = None;
        await_close_answer(&mut session.socket);
    }
    let _ = session.socket.flush();
}

/// Reads and drops what the client sends until it answers the close or
/// [`CLOSE_WAIT`] passes. Dropping a TCP stream with bytes unread resets it,
/// and on Windows a reset discards a close frame the client hasn't read yet.
fn await_close_answer(socket: &mut Socket) {
    let deadline = Instant::now() + CLOSE_WAIT;
    socket.get_mut().get_mut().end_reads_at(deadline);
    while socket.read().is_ok() {}
}

/// Where the session stops: `Some(code)` closes the socket with that code, `None` just drops it.
type End = Option<u16>;

/// `None` keeps the session going; `Some(end)` stops it.
type Flow = Option<End>;

/// Whether the authority has published the socket's herd, as far as its log was read.
#[derive(Default)]
struct Published {
    through: u64,
    by_authority: bool,
}

impl Published {
    /// Reads `herd`'s events since the last call for one the authority published.
    fn by_authority(&mut self, log: &dyn HerdLog, herd: &str) -> Result<bool, LogError> {
        if self.by_authority {
            return Ok(true);
        }
        let events = match log.read_after(herd, self.through) {
            Err(LogError::UnknownHerd(_)) => return Ok(false),
            Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
            read => read,
        }?;
        self.through = events.last().map_or(self.through, |event| event.seq);
        self.by_authority = events
            .iter()
            .any(|event| Writer::publishing(&event.write_id) == Some(Writer::Authority));
        Ok(self.by_authority)
    }
}

struct Session<'a> {
    socket: Socket,
    herd: &'a str,
    log: &'a dyn HerdLog,
    holder: CurrentHolder<'a>,
    hosts: &'a Hosts,
    /// Held while the socket follows the herd as its device's host.
    hosting: Option<Following<'a>>,
    published: Published,
    /// The cursor the client has been sent through, once it has taken a snapshot or follow.
    follow: Option<u64>,
    opened: bool,
    heard: Instant,
    pinged: Instant,
    checked: Instant,
}

impl Session<'_> {
    fn run(&mut self) -> End {
        loop {
            if self.heard.elapsed() > SILENCE {
                return None;
            }
            if self.checked.elapsed() > REVOKE_CHECK {
                self.checked = Instant::now();
                if let Err(end) = self.current_holder() {
                    return end;
                }
            }
            if self.pinged.elapsed() > PING_EVERY {
                self.pinged = Instant::now();
                if self.socket.send(Message::Ping(Default::default())).is_err() {
                    return None;
                }
            }
            match self.socket.read() {
                Ok(message) => {
                    self.heard = Instant::now();
                    if let Some(end) = self.received(message) {
                        return end;
                    }
                }
                Err(Error::Io(e)) if is_timeout(&e) => {}
                Err(_) => return None,
            }
            if let Some(end) = self.poll() {
                return end;
            }
        }
    }

    fn received(&mut self, message: Message) -> Flow {
        match message {
            Message::Text(text) => self.message(text.as_str()),
            Message::Binary(_) => self.bad_message("send JSON text frames"),
            Message::Close(_) => Some(None),
            _ => None,
        }
    }

    fn message(&mut self, text: &str) -> Flow {
        if text == PING {
            return self.reply(&json!({"type": "pong"}));
        }
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return self.bad_message("a message is one JSON object");
        };
        match (message["type"].as_str(), self.opened) {
            (Some("write"), _) => self.write(&message),
            (Some("snapshot"), false) => self.snapshot(),
            (Some("follow"), false) => self.follow(&message),
            (Some("snapshot" | "follow"), true) => {
                self.bad_message("a socket takes one snapshot or follow")
            }
            _ => self.bad_message("unknown message type"),
        }
    }

    fn write(&mut self, message: &Value) -> Flow {
        let (Some(write_id), Some(body)) = (message["write_id"].as_str(), message.get("body"))
        else {
            return self.bad_message("a write has a write_id and a body");
        };
        if write_id.starts_with("authority:") {
            let frame = error_frame(
                "bad_write_id",
                "write IDs starting authority: belong to the authority",
                Some(write_id),
            );
            return self.reply(&frame);
        }
        let mut body = body.clone();
        let holder = match self.current_holder() {
            Ok(holder) => holder,
            Err(end) => return Some(end),
        };
        if let Some(why) = crate::shepherd_mail::refused_on_socket(&body) {
            return self.reply(&error_frame("forbidden", why, Some(write_id)));
        }
        if let Err(message) = holder.stamp(&mut body) {
            return self.reply(&error_frame("forbidden", &message, Some(write_id)));
        }
        let kind = body["kind"].as_str().unwrap_or_default();
        let writer = Writer::Device(holder.device.clone());
        if let Some(why) = writer.refused_as_publisher(write_id, kind) {
            return self.reply(&error_frame("forbidden", why, Some(write_id)));
        }
        if herd_state::is_published(kind) {
            let refused = match writer.writes_state_as(write_id, kind) {
                false => Some("only a herd's publisher writes its state"),
                true => match self.authority_publishes() {
                    Ok(why) => why,
                    Err(error) => return self.refuse(&error, Some(write_id)),
                },
            };
            if let Some(why) = refused {
                return self.reply(&error_frame("forbidden", why, Some(write_id)));
            }
        }
        if body["kind"] == "request.done" && self.hosts.is_own(&holder.device) {
            let message = format!(
                "{} is the authority's own name; only the authority answers as it",
                holder.device
            );
            return self.reply(&error_frame("forbidden", &message, Some(write_id)));
        }
        if body["kind"] == "request" {
            match self.hosts.refusal(self.log, self.herd, write_id, &body) {
                Ok(None) => {}
                Ok(Some(error)) | Err(error) => return self.refuse(&error, Some(write_id)),
            }
        }
        match self.log.append(self.herd, write_id, body) {
            Ok(outcome) => {
                if Writer::publishing(write_id) == Some(writer) {
                    self.hosts
                        .published(&holder.device, self.herd, SystemTime::now());
                }
                let (seq, duplicate) = match outcome {
                    Appended::New(seq) => (seq, false),
                    Appended::Duplicate(seq) => (seq, true),
                };
                let ack = json!({"type": "ack", "write_id": write_id, "seq": seq, "duplicate": duplicate});
                self.reply(&ack)
            }
            Err(error) => self.refuse(&error, Some(write_id)),
        }
    }

    /// Why no device publishes the herd's state: this machine defines the
    /// herd, and no device published it first, or it has published it before.
    fn authority_publishes(&mut self) -> Result<Option<&'static str>, LogError> {
        let defined = (self.hosts.defines)(self.herd)
            .map_err(|e| LogError::Internal(format!("read the herd definitions: {e:#}")))?;
        if defined && !published_by_device(self.log, &self.hosts.publishers, self.herd)? {
            return Ok(Some(
                "the authority's own machine has a herd of that name; rename this one",
            ));
        }
        let published = self.published.by_authority(self.log, self.herd)?;
        Ok(published.then_some("the authority publishes this herd's state itself"))
    }

    fn snapshot(&mut self) -> Flow {
        self.opened = true;
        match self.log.snapshot(self.herd) {
            Ok(snapshot) => {
                let frame =
                    json!({"type": "snapshot", "cursor": snapshot.cursor, "state": snapshot.state});
                self.follow = Some(snapshot.cursor);
                self.reply(&frame)
            }
            Err(error) => self.refuse(&error, None),
        }
    }

    fn follow(&mut self, message: &Value) -> Flow {
        let Some(cursor) = message["cursor"].as_u64() else {
            return self.bad_message("a follow has a cursor");
        };
        self.opened = true;
        match self.log.read_after(self.herd, cursor) {
            Ok(events) => {
                let Some(last) = self.send_events(cursor, &events) else {
                    return Some(None);
                };
                self.follow = Some(last);
                if message["host"] == true {
                    let holder = match self.current_holder() {
                        Ok(holder) => holder,
                        Err(end) => return Some(end),
                    };
                    // An operator's device can't answer, so it hosts nothing.
                    if holder.role == super::Role::Owner {
                        self.hosting = Some(self.hosts.follow(&holder.device, self.herd));
                    }
                }
                self.reply(&json!({"type": "caught_up", "cursor": last}))
            }
            Err(error) => self.refuse(&error, None),
        }
    }

    /// Sends each event and returns the last one's `seq`, or `cursor` if there were none; `None` if the socket is gone.
    fn send_events(&mut self, cursor: u64, events: &[Event]) -> Option<u64> {
        let mut last = cursor;
        for event in events {
            let frame = json!({"type": "event", "seq": event.seq, "write_id": event.write_id, "body": event.body});
            if !self.send(&frame) {
                return None;
            }
            last = event.seq;
        }
        Some(last)
    }

    fn poll(&mut self) -> Flow {
        let sent = self.follow?;
        match self.log.read_after(self.herd, sent) {
            Ok(events) if events.is_empty() => None,
            Ok(events) => match self.send_events(sent, &events) {
                Some(last) => {
                    self.follow = Some(last);
                    None
                }
                None => Some(None),
            },
            Err(error) => self.refuse(&error, None),
        }
    }

    /// Who holds the device now; `Err` holds how the session ends when it is revoked or can't be told.
    fn current_holder(&self) -> Result<Holder, End> {
        match (self.holder)() {
            Ok(Some(holder)) => Ok(holder),
            Ok(None) => Err(Some(REVOKED)),
            Err(_) => Err(Some(INTERNAL)),
        }
    }

    fn bad_message(&mut self, message: &str) -> Flow {
        self.reply(&error_frame("bad_message", message, None))
    }

    fn refuse(&mut self, error: &LogError, write_id: Option<&str>) -> Flow {
        let mut frame = error_frame(error.code(), &error.to_string(), write_id);
        match error {
            LogError::CursorAhead { cursor, head } => {
                frame["cursor"] = json!(cursor);
                frame["head"] = json!(head);
            }
            LogError::CursorCompacted { cursor, compacted } => {
                frame["cursor"] = json!(cursor);
                frame["compacted"] = json!(compacted);
            }
            LogError::HostNotConnected(host) => frame["host"] = json!(host),
            LogError::HostOutOfDate(host) => {
                frame["host"] = json!(host);
                frame["out_of_date"] = json!(true);
            }
            LogError::CaseTwin { held, .. } => frame["held"] = json!(held),
            LogError::QuotaExceeded { message, .. } => frame["message"] = json!(message),
            LogError::RateLimited { retry_after_ms, .. } => {
                frame["retry_after_ms"] = json!(retry_after_ms);
            }
            _ => {}
        }
        if !self.send(&frame) {
            return Some(None);
        }
        match (error, write_id) {
            // Only what reads the herd ends with it.
            (LogError::UnknownHerd(_), Some(_)) => None,
            _ => close_code(error.code()).map(Some),
        }
    }

    fn reply(&mut self, frame: &Value) -> Flow {
        match self.send(frame) {
            true => None,
            false => Some(None),
        }
    }

    fn send(&mut self, frame: &Value) -> bool {
        self.socket.send(Message::text(frame.to_string())).is_ok()
    }
}

/// Whether a write under `write_id` is in `herd`'s log already, so a retry
/// of it is acked as a duplicate rather than refused.
fn landed(log: &dyn HerdLog, herd: &str, write_id: &str) -> bool {
    let events = match log.read_after(herd, 0) {
        Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
        read => read,
    };
    events.is_ok_and(|events| events.iter().any(|e| e.write_id == write_id))
}

fn error_frame(code: &str, message: &str, write_id: Option<&str>) -> Value {
    let mut frame = json!({"type": "error", "code": code, "message": message});
    if let Some(write_id) = write_id {
        frame["write_id"] = json!(write_id);
    }
    frame
}

/// The close code each error ends the socket with; refusals that keep it open have none.
fn close_code(code: &str) -> Option<u16> {
    match code {
        "unknown_herd" => Some(4404),
        "cursor_ahead" => Some(4409),
        "cursor_compacted" => Some(4410),
        "internal" => Some(INTERNAL),
        _ => None,
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}
