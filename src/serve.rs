//! `loopherd authority serve`: herd logs over TLS, on the wire `docs/protocol.md` describes.

mod client;
mod deadline;
mod host_states;
mod http;
mod identity;
mod join;
mod journal;
mod people;
mod phone;
mod shown;
mod socket;
#[cfg(test)]
mod tests;
mod tls;
mod trust;
mod turned_away;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::json;

use crate::herd_log::{HerdLog, LogError};
#[cfg(test)]
pub(crate) use client::Certificate;
pub use client::LookupFailed;
pub(crate) use client::RemoteLog;
pub(crate) use client::{RECONNECT_BACKOFF, RECONNECT_TRIES};
use deadline::DeadlineStream;
use identity::Identity;
pub use identity::hex;
pub use join::{
    Join, Joined, PAIR_AGAIN, TokenHidden, has_served, host_label, join, joined, kept_url, local,
    one_form, paired_device, paired_url, pairing_key, token_dir, token_members_could_read,
};
pub use journal::{JournaledLog, is_served};
pub use people::{RemotePeople, hosted_people, people_now, people_of, remote_people};
pub use phone::{lan_ip, phone_url, qr};
pub use shown::{KeepsPrivate, device_publishing};
use trust::Refused;
#[cfg(test)]
pub(crate) use trust::token_sha256;
pub(crate) use trust::write_private;
pub use trust::{Holder, Person, Role, Trust, default_person_name, person_by_name_or_id};

/// How long a connection may take to send its whole request, TLS handshake included.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// Where the authority this machine serves journals its herds' logs, in the state dir.
pub fn log_dir(state: &std::path::Path) -> PathBuf {
    state.join("authority").join("log")
}

pub struct Config {
    pub listen: Vec<SocketAddr>,
    /// The config dir's `authority/`: the certificate, its key, and the trust files.
    pub dir: PathBuf,
    pub log: Arc<dyn HerdLog>,
    pub request_timeout: Duration,
    /// Whether this machine defines a herd itself, so its own publisher alone writes the herd's state.
    pub defines: Defines,
    /// Which of the herds defined here no client sees.
    pub keeps_private: KeepsPrivate,
}

pub type Defines = Box<dyn Fn(&str) -> Result<bool> + Send + Sync>;

pub struct Running {
    addrs: Vec<SocketAddr>,
    fingerprint: [u8; 32],
    stop: Arc<AtomicBool>,
    publishing: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

pub fn start(config: Config) -> Result<Running> {
    let identity = Identity::load_or_create(&config.dir)?;
    let label = host_label(config.dir.parent());
    let trust = Trust::at(config.dir.clone());
    trust.adopt()?;
    let shared = Arc::new(Shared {
        tls: identity.server_config()?,
        hosts: socket::Hosts::new(label, config.defines),
        trust,
        log: Arc::new(shown::Shown {
            log: config.log,
            keeps_private: config.keeps_private,
            publishers: Default::default(),
        }),
        request_timeout: config.request_timeout,
    });
    let listeners = config
        .listen
        .iter()
        .map(|addr| TcpListener::bind(addr).with_context(|| format!("listen on {addr}")))
        .collect::<Result<Vec<_>>>()?;
    let addrs = listeners
        .iter()
        .map(TcpListener::local_addr)
        .collect::<std::io::Result<Vec<_>>>()?;
    match (&shared.hosts.label, addrs.first()) {
        (Some(label), Some(addr)) => join::pair_local(
            &shared.trust,
            &config.dir,
            label,
            wake_address(*addr),
            &identity.fingerprint,
        ),
        _ => join::unpair_local(&shared.trust, &config.dir),
    }
    .context("pair this machine's own CLI")?;
    let stop = Arc::new(AtomicBool::new(false));
    let (publishing, stopping, started) = (shared.clone(), stop.clone(), SystemTime::now());
    let publishing = thread::spawn(move || {
        let Shared { log, hosts, .. } = &*publishing;
        host_states::run(log.as_ref(), hosts, started, &stopping)
    });
    for listener in listeners {
        let (shared, stop) = (shared.clone(), stop.clone());
        thread::spawn(move || accept(listener, &shared, &stop));
    }
    Ok(Running {
        addrs,
        fingerprint: identity.fingerprint,
        stop,
        publishing: Some(publishing),
        shared,
    })
}

/// The SHA-256 of the certificate `serve` presents from `dir`, made now if it has none yet.
pub fn fingerprint(dir: &std::path::Path) -> Result<[u8; 32]> {
    Ok(Identity::load_or_create(dir)?.fingerprint)
}

impl Running {
    /// The addresses bound, with any port 0 resolved.
    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.shared.hosts.wake();
        for addr in &self.addrs {
            let _ = TcpStream::connect(wake_address(*addr));
        }
        // Joined so no host.state lands in the log once the serve has stopped.
        if let Some(publishing) = self.publishing.take() {
            let _ = publishing.join();
        }
    }
}

/// An unspecified bind address can't be connected to on every platform; wake it through loopback.
fn wake_address(bound: SocketAddr) -> SocketAddr {
    match (bound.ip().is_unspecified(), bound) {
        (false, _) => bound,
        (true, SocketAddr::V4(_)) => (Ipv4Addr::LOCALHOST, bound.port()).into(),
        (true, SocketAddr::V6(_)) => (Ipv6Addr::LOCALHOST, bound.port()).into(),
    }
}

fn accept(listener: TcpListener, shared: &Arc<Shared>, stop: &AtomicBool) {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let tcp = match stream {
            Ok(tcp) => tcp,
            Err(_) => {
                thread::sleep(ACCEPT_BACKOFF);
                continue;
            }
        };
        let shared = shared.clone();
        thread::spawn(move || shared.connection(tcp));
    }
}

struct Shared {
    tls: Arc<ServerConfig>,
    hosts: socket::Hosts,
    trust: Trust,
    log: Arc<dyn HerdLog>,
    request_timeout: Duration,
}

impl Shared {
    fn connection(&self, tcp: TcpStream) {
        let deadline = Instant::now() + self.request_timeout;
        let _ = tcp.set_write_timeout(Some(WRITE_TIMEOUT));
        let Ok(conn) = ServerConnection::new(self.tls.clone()) else {
            return;
        };
        let mut stream = StreamOwned::new(conn, DeadlineStream::new(tcp, deadline));
        let Ok(head) = http::read_head(&mut stream) else {
            return;
        };
        match self.dispatch(&mut stream, &head) {
            Ok(None) => {}
            Ok(Some(upgrade)) => {
                http::reply_switching(&mut stream, &upgrade.key);
                let socket = tungstenite::WebSocket::from_raw_socket(
                    stream,
                    tungstenite::protocol::Role::Server,
                    None,
                );
                let holder = || self.trust.authorize(&upgrade.token);
                socket::run(
                    socket,
                    &upgrade.herd,
                    self.log.as_ref(),
                    &holder,
                    &self.hosts,
                );
            }
            Err(failure) => failure.send(&mut stream),
        }
    }

    /// The device that publishes each of `herds` this machine doesn't.
    fn published_by(&self, herds: &[String]) -> Result<BTreeMap<String, String>, LogError> {
        let mut devices = BTreeMap::new();
        for herd in herds {
            let device = self.hosts.publishers.device(self.log.as_ref(), herd)?;
            if let Some(device) = device {
                devices.insert(herd.clone(), device);
            }
        }
        Ok(devices)
    }

    /// Those of `herds` that a paired device of `holder`'s person publishes, given who publishes
    /// each this machine doesn't. The rest are this machine's own, whose commands act as the owner
    /// person's (D278 item 2).
    fn published_by_person(
        &self,
        holder: &Holder,
        herds: &[String],
        published_by: &BTreeMap<String, String>,
    ) -> Result<Vec<String>> {
        let people = self.trust.people()?;
        let is_own = |p: &Person| p.role == Role::Owner && p.removed_at.is_none();
        let own = people.iter().find(|view| is_own(&view.person));
        let own = own.map(|view| &view.person.id);
        let asking = holder.person.as_ref().or(own);
        let devices = (people.iter().find(|view| Some(&view.person.id) == asking))
            .map_or(&[][..], |view| &view.devices);
        let theirs = |herd: &&String| match published_by.get(*herd) {
            Some(device) => devices.contains(device),
            None => asking.is_some() && asking == own,
        };
        Ok(herds.iter().filter(theirs).cloned().collect())
    }

    /// Every path but pairing and the phone page's files needs a paired device's token, checked before any route answers.
    fn dispatch(
        &self,
        stream: &mut Conn,
        head: &http::Head,
    ) -> Result<Option<Upgrade>, http::Failure> {
        let (path, query) = head.path.split_once('?').unwrap_or((&head.path, ""));
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let method = head.method.as_str();
        if let ("POST", ["v1", "pair"]) = (method, segments.as_slice()) {
            let paired = self.pair(stream, head)?;
            http::reply_json(stream, 200, &paired);
            return Ok(None);
        }
        if let ("GET", Some(asset)) = (method, phone::asset(path)) {
            http::reply_asset(stream, asset.content_type, asset.body);
            return Ok(None);
        }
        let (token, holder) = self.authorize(head)?;
        if holder.phone && !matches!(segments.as_slice(), ["v1", "phone", ..]) {
            return Err(http::Failure::new(
                403,
                "forbidden",
                "a phone's token opens only the /v1/phone/ endpoints",
            ));
        }
        match (method, segments.as_slice()) {
            ("POST", ["v1", "phone", "herds", raw, "requests"]) => {
                let sent = http::read_body(stream, head, http::REQUEST_BODY)
                    .map_err(|e| http::Failure::new(400, "bad_message", e.to_string()))?;
                let (_, now) = self.authorize(head)?;
                let sent = phone::request(
                    self.log.as_ref(),
                    &self.hosts,
                    &herd_name(raw)?,
                    &now,
                    &sent,
                )?;
                http::reply_json(stream, 200, &sent);
                Ok(None)
            }
            ("GET", ["v1", "herds"]) => {
                let herds = self.log.herds().map_err(internal)?;
                let published_by = self.published_by(&herds).map_err(internal)?;
                let by_you = self.published_by_person(&holder, &herds, &published_by);
                let by_you = by_you.map_err(|e| internal(format!("{e:#}")))?;
                let now = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
                let listing = json!({
                    "herds": herds, "self_hosted": true, "published_by": published_by,
                    "published_by_you": by_you, "now": now,
                });
                http::reply_json(stream, 200, &listing);
                Ok(None)
            }
            ("GET", ["v1", "people"]) => {
                let people = self.trust.people().map_err(internal)?;
                let people: Vec<Person> = people.into_iter().map(|view| view.person).collect();
                let listing = json!({"people": people, "you": holder.person});
                http::reply_json(stream, 200, &listing);
                Ok(None)
            }
            ("GET", ["v1", "herds", raw, "log"]) => {
                let herd = herd_name(raw)?;
                let key = http::websocket_key(head).ok_or_else(|| {
                    http::Failure::new(426, "bad_message", "the log is a WebSocket")
                })?;
                Ok(Some(Upgrade { herd, key, token }))
            }
            ("GET", ["v1", "phone", "state"]) => {
                let since = http::query_value(query, "since");
                let mut state = phone::state(
                    self.log.as_ref(),
                    &self.hosts.publishers,
                    &self.trust,
                    &holder,
                    since.as_deref(),
                )?;
                let (_, now) = self.authorize(head)?;
                if now.role != holder.role {
                    state = phone::state(
                        self.log.as_ref(),
                        &self.hosts.publishers,
                        &self.trust,
                        &now,
                        None,
                    )?;
                }
                http::reply_json(stream, 200, &state);
                Ok(None)
            }
            ("GET", ["v1", "phone", "herds", raw, "requests", seq]) => {
                let seq = seq
                    .parse()
                    .map_err(|_| http::Failure::new(404, "not_found", "no such path"))?;
                let answer = phone::answer(
                    self.log.as_ref(),
                    &self.hosts.publishers,
                    &herd_name(raw)?,
                    seq,
                )?;
                self.authorize(head)?;
                http::reply_json(stream, 200, &answer);
                Ok(None)
            }
            ("GET", _) => Err(http::Failure::new(404, "not_found", "no such path")),
            _ => Err(http::Failure::new(
                405,
                "method_not_allowed",
                "the authority reads over GET, and pairs and takes the phone's requests over POST",
            )),
        }
    }

    fn pair(
        &self,
        stream: &mut Conn,
        head: &http::Head,
    ) -> Result<serde_json::Value, http::Failure> {
        let bad = |why: &str| http::Failure::new(400, "bad_message", why.to_string());
        let body =
            http::read_body(stream, head, http::PAIR_BODY).map_err(|e| bad(&e.to_string()))?;
        let request: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| bad("send {\"code\": …, \"device\": …}"))?;
        let (Some(code), Some(device)) = (request["code"].as_str(), request["device"].as_str())
        else {
            return Err(bad("send {\"code\": …, \"device\": …}"));
        };
        let phone = match &request["phone"] {
            serde_json::Value::Null => false,
            serde_json::Value::Bool(phone) => *phone,
            _ => return Err(bad("phone is true or false")),
        };
        match self.trust.redeem(code, device, phone, SystemTime::now()) {
            Ok(Ok(token)) => Ok(json!({ "device": device, "token": token })),
            Ok(Err(Refused::BadDeviceName)) => Err(http::Failure::new(
                400,
                "bad_device_name",
                "a device name is 1 to 64 letters, digits, -, _ or ., starting with a letter or digit",
            )),
            Ok(Err(Refused::BadCode)) => Err(http::Failure::new(
                403,
                "bad_pairing_code",
                "that pairing code is wrong, used or expired",
            )),
            Ok(Err(Refused::DeviceExists)) => Err(http::Failure::new(
                409,
                "device_exists",
                format!("a device named {device} is already paired; revoke it first"),
            )),
            Ok(Err(Refused::OwnName)) => Err(http::Failure::new(
                409,
                "device_exists",
                format!("{device} is the authority's own name; pair under another"),
            )),
            Ok(Err(Refused::NameOfAnother(whose))) => Err(http::Failure::new(
                409,
                "device_name_taken",
                match whose {
                    Some(name) => format!(
                        "{device} was {name}'s device; pick another name, or if it is still {name}'s, \
                         pair it with a code from `loopherd authority pair --person {name}`"
                    ),
                    None => format!("{device} was an earlier device's name; pick another name"),
                },
            )),
            Err(e) => Err(internal(format!("{e:#}"))),
        }
    }

    /// The request's bearer token and who holds it, if a paired device does.
    fn authorize(&self, head: &http::Head) -> Result<(String, Holder), http::Failure> {
        let token = http::bearer_token(head).ok_or_else(|| {
            http::Failure::new(401, "unauthorized", "send Authorization: Bearer <token>")
        })?;
        match self.trust.authorize(token).map_err(internal)? {
            Some(holder) => Ok((token.to_string(), holder)),
            None => Err(http::Failure::new(
                401,
                "unauthorized",
                "that token is not a paired device's",
            )),
        }
    }
}

struct Upgrade {
    herd: String,
    key: String,
    token: String,
}

type Conn = StreamOwned<ServerConnection, DeadlineStream>;

/// A herd named by one percent-encoded path segment, under the journal's stricter rule whatever log is served.
fn herd_name(raw: &str) -> Result<String, http::Failure> {
    http::percent_decode(raw)
        .filter(|herd| crate::herd::is_name(herd) && journal::is_journal_name(herd))
        .ok_or_else(|| {
            http::Failure::new(
                400,
                "bad_herd_name",
                "a herd name is not empty, doesn't start with '.', has no control character or any of \\/:*?\"<>|, and is at most 200 bytes",
            )
        })
}

fn internal(error: impl std::fmt::Display) -> http::Failure {
    http::Failure::new(500, "internal", format!("the authority failed: {error}"))
}
