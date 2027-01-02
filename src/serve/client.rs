//! A `HerdLog` reached over the authority's TLS socket. It accepts only the certificate whose fingerprint it was pinned to, or, for an authority paired through this machine's roots, any certificate that chains to one.

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme,
    StreamOwned,
};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::client::ClientHandshake;
use tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tungstenite::{HandshakeError, Message, WebSocket};

use super::tls::{fingerprint_of, provider};
use super::turned_away::{self, paused_wait_ms};
use crate::herd_log::{
    Appended, Batches, Event, Follow, FollowStop, Followed, HerdLog, Listing, LogError, Snapshot,
    Write as Writes,
};

/// The longest frame taken, as a snapshot is one (D516): the longest message tungstenite takes by default.
const MAX_FRAME: usize = 64 << 20;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Without it, a host that drops packets holds the connect for the OS's own limit, over two minutes on Linux.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TRIES: u32 = 20;
/// How long a followed socket may stay silent before it is pinged, and then how long the ping may go unanswered before the socket counts as dead.
/// A host pings this often whatever it hears.
const PING_AFTER: Duration = Duration::from_secs(15);
const _: () = assert!(
    2 * PING_AFTER.as_millis() <= 30_000,
    "a dead authority must be found within 30 s (D450)"
);
/// The one spelling of a ping an authority answers, with a `pong` (D450).
pub(super) const PING: &str = r#"{"type":"ping"}"#;
/// The close codes of a socket whose client is turned away.
const ACCOUNT_SUSPENDED: u16 = 4403;
const SERVICE_PAUSED: u16 = 4503;
const CONNECT_BACKOFF: Duration = Duration::from_millis(10);
/// How often a follower whose socket dropped tries to open another before giving up.
pub(crate) const RECONNECT_TRIES: u32 = 5;
/// How long a follower waits before its first try, and that much longer before each after it.
pub(crate) const RECONNECT_BACKOFF: Duration = Duration::from_millis(200);

/// The authority's host name couldn't be looked up, as on a machine that is offline.
#[derive(Debug, Clone)]
pub struct LookupFailed(String);

impl std::fmt::Display for LookupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LookupFailed {}

/// Looks an authority's host name up.
type Lookup = Arc<dyn Fn() -> std::io::Result<Vec<SocketAddr>> + Send + Sync>;

/// Where an authority listens, and the name its certificate is checked against.
#[derive(Clone)]
pub struct Address {
    /// Every address the host resolved to, in the order to try them, or the one a
    /// later lookup found and the authority proved its own. Clones share it.
    sockets: Arc<Mutex<Vec<SocketAddr>>>,
    /// Looks the host up again; `None` for an address that came from no name.
    lookup: Option<Lookup>,
    /// `<host>:<port>` as the URL gave it, for `Host` headers.
    host_port: String,
    name: ServerName<'static>,
    /// How long one read or write may wait on the authority.
    io_timeout: Duration,
}

impl Address {
    /// The authority at `https://<host>:<port>`, its host looked up now.
    pub fn of_url(url: &str) -> Result<Self> {
        let host_port = url.trim_start_matches("https://").trim_end_matches('/');
        let named = host_port.to_string();
        Self::looked_up_by(
            host_port,
            Arc::new(move || Ok(named.to_socket_addrs()?.collect())),
        )
    }

    /// The authority at `host_port`, its host looked up now with `lookup`.
    pub(super) fn looked_up_by(host_port: &str, lookup: Lookup) -> Result<Self> {
        let sockets = lookup().map_err(|e| LookupFailed(format!("look up {host_port}: {e}")))?;
        Ok(Address {
            lookup: Some(lookup),
            ..Self::at(host_port, sockets)?
        })
    }

    fn at(host_port: &str, sockets: Vec<SocketAddr>) -> Result<Self> {
        let first = sockets
            .first()
            .with_context(|| format!("{host_port} has no address"))?
            .ip();
        let host = host_port
            .rsplit_once(':')
            .map_or(host_port, |(host, _)| host)
            .trim_start_matches('[')
            .trim_end_matches(']');
        Ok(Address {
            sockets: Arc::new(Mutex::new(sockets)),
            lookup: None,
            host_port: host_port.to_string(),
            // A scoped IPv6 literal such as fe80::1%2 is no server name; its address still is.
            name: ServerName::try_from(host.to_string())
                .unwrap_or_else(|_| ServerName::IpAddress(first.into())),
            io_timeout: IO_TIMEOUT,
        })
    }

    pub(super) fn sockets(&self) -> Vec<SocketAddr> {
        self.sockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// This address, connected to at `socket` instead.
    #[cfg(test)]
    pub(super) fn connecting_to(self, socket: SocketAddr) -> Self {
        Address {
            sockets: Arc::new(Mutex::new(vec![socket])),
            lookup: None,
            ..self
        }
    }

    /// The addresses a new lookup of the host finds beside `tried`; none when this `round` already made its one.
    fn found_beside(&self, tried: &[SocketAddr], round: &Round) -> Vec<SocketAddr> {
        let Some(lookup) = &self.lookup else {
            return Vec::new();
        };
        if round.looked_up.replace(true) {
            return Vec::new();
        }
        let mut found = lookup().unwrap_or_default();
        found.retain(|socket| !tried.contains(socket));
        found
    }

    /// Keeps only `socket`, which proved to be the authority. An address that
    /// merely accepts connections would hide every later lookup.
    fn keep(&self, socket: SocketAddr) {
        *self.sockets.lock().unwrap_or_else(PoisonError::into_inner) = vec![socket];
    }

    pub(super) fn waiting_at_most(self, io_timeout: Duration) -> Self {
        Address { io_timeout, ..self }
    }
}

/// One request, or one [`Follow::next`] with all its reconnects: it looks its authority's host up again at most once.
#[derive(Default)]
struct Round {
    looked_up: Cell<bool>,
}

impl Round {
    /// A round that makes no lookup.
    fn without_lookup() -> Self {
        Round {
            looked_up: Cell::new(true),
        }
    }
}

impl From<SocketAddr> for Address {
    fn from(socket: SocketAddr) -> Self {
        Address {
            sockets: Arc::new(Mutex::new(vec![socket])),
            lookup: None,
            host_port: socket.to_string(),
            name: ServerName::IpAddress(socket.ip().into()),
            io_timeout: IO_TIMEOUT,
        }
    }
}

/// How a client knows its authority's certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Certificate {
    /// Only the certificate with this SHA-256, as paired: a self-signed authority.
    Pinned([u8; 32]),
    /// Any certificate for the authority's host that chains to a root this machine trusts.
    Public,
}

#[derive(Clone)]
pub struct RemoteLog {
    address: Address,
    pairing: turned_away::Pairing,
    suspended_wait: Duration,
    tls: Arc<ClientConfig>,
}

type Stream = StreamOwned<ClientConnection, TcpStream>;
pub(super) type Socket = WebSocket<Stream>;

impl RemoteLog {
    pub fn new(
        address: Address,
        certificate: Certificate,
        token: impl Into<String>,
    ) -> Result<Self> {
        Ok(RemoteLog {
            pairing: turned_away::Pairing {
                host_port: address.host_port.clone(),
                certificate,
                token: token.into(),
            },
            address,
            suspended_wait: turned_away::SUSPENDED_WAIT,
            tls: client_config(Some(certificate))?,
        })
    }

    /// Whether `other` reaches the same authority with the same token.
    pub(super) fn is_paired_as(&self, other: &RemoteLog) -> bool {
        self.pairing == other.pairing
    }

    /// Has a suspended account wait `suspended_wait`, not [`turned_away::SUSPENDED_WAIT`], before it asks again.
    #[cfg(test)]
    pub fn asking_again_after(self, suspended_wait: Duration) -> Self {
        RemoteLog {
            suspended_wait,
            ..self
        }
    }

    pub(super) fn tls_stream(&self) -> Result<Stream, LogError> {
        tls_stream(&self.address, &self.tls, &Round::default())
    }

    pub(super) fn socket(&self, herd: &str) -> Result<Socket, LogError> {
        self.open(herd, None)
    }

    /// [`RemoteLog::socket`], opened as one of `round`'s tries.
    fn socket_in(&self, round: &Round, herd: &str) -> Result<Socket, LogError> {
        self.unless_turned_away(|| self.upgraded(round, herd, None))
    }

    /// What `ask` hears over a new connection, or, while the authority has
    /// this pairing wait, its last answer without connecting.
    fn unless_turned_away<T>(
        &self,
        ask: impl FnOnce() -> Result<T, LogError>,
    ) -> Result<T, LogError> {
        match self.pairing.told() {
            Some(error) => Err(error),
            None => self.heeding(ask()),
        }
    }

    /// `heard` from the authority, kept if it turned this pairing away. Never
    /// given what [`RemoteLog::unless_turned_away`] returns, whose wait would start over.
    fn heeding<T>(&self, heard: Result<T, LogError>) -> Result<T, LogError> {
        if let Err(error) = &heard {
            self.pairing.heed(error, self.suspended_wait);
        }
        heard
    }

    /// The next frame of `herd`'s `socket`, or the error it carries.
    fn frame(&self, socket: &mut Socket, herd: &str) -> Result<Value, LogError> {
        self.heeding(next(socket).and_then(|frame| expect(frame, herd, None)))
    }

    /// Opens a socket to `herd`'s log; a refusal of the upgrade names `write_id`, the write it was opened for.
    pub(super) fn open(&self, herd: &str, write_id: Option<&str>) -> Result<Socket, LogError> {
        self.unless_turned_away(|| self.upgraded(&Round::default(), herd, write_id))
    }

    fn upgraded(
        &self,
        round: &Round,
        herd: &str,
        write_id: Option<&str>,
    ) -> Result<Socket, LogError> {
        let mut request = format!("wss://{}{}", self.address.host_port, log_path(herd))
            .into_client_request()
            .map_err(transport)?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", self.pairing.token)
                .parse()
                .map_err(transport)?,
        );
        let stream = tls_stream(&self.address, &self.tls, round)?;
        let config = WebSocketConfig::default().max_frame_size(Some(MAX_FRAME));
        let (socket, _) = tungstenite::client::client_with_config(request, stream, Some(config))
            .map_err(|e| handshake_error(e, self.address.io_timeout, herd, write_id))?;
        Ok(socket)
    }
}

impl RemoteLog {
    /// The authority's people, as `GET /v1/people` answers; `None` from one without that path.
    pub fn people(&self) -> Result<Option<Value>, LogError> {
        match self.get("/v1/people")? {
            (200, people) => Ok(Some(people)),
            (404, _) => Ok(None),
            (_, reply) => self.heeding(Err(error_of(&reply, "", None))),
        }
    }

    /// The status and JSON body of a `GET` of `path`.
    fn get(&self, path: &str) -> Result<(u16, Value), LogError> {
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            self.address.host_port, self.pairing.token
        );
        self.unless_turned_away(|| {
            exchange(&mut self.tls_stream()?, &request)
                .map_err(|e| e.downcast().unwrap_or_else(transport))
        })
    }

    /// Follows `herd`'s log after `cursor`. The socket opens at the first [`Follower::next`].
    pub fn follow(&self, herd: &str, cursor: u64) -> Follower {
        Follower {
            log: self.clone(),
            herd: herd.to_string(),
            cursor,
            hosting: false,
            ping_after: PING_AFTER,
            socket: None,
            stop: FollowStop::default(),
            round: Round::default(),
        }
    }

    /// Follows as [`RemoteLog::follow`] does, as a host of `herd`'s members:
    /// while it's open, requests addressed to this device are taken.
    pub fn follow_as_host(&self, herd: &str, cursor: u64) -> Follower {
        Follower {
            hosting: true,
            ..self.follow(herd, cursor)
        }
    }
}

/// One herd's log followed over the socket. When the socket drops it opens
/// another from the last event it handed out, so it neither misses nor
/// repeats one. When compaction drops the events it still owes, it hands out
/// the herd's snapshot and follows on after that.
pub struct Follower {
    log: RemoteLog,
    herd: String,
    cursor: u64,
    hosting: bool,
    ping_after: Duration,
    socket: Option<FollowedSocket>,
    stop: FollowStop,
    /// The [`Follow::next`] under way.
    round: Round,
}

/// An open follow, and whether it was ever pinged.
struct FollowedSocket {
    socket: Socket,
    pinged: bool,
    /// When a host's next ping is due; `None` for a follow that pings only after silence.
    ping_due: Option<Instant>,
    ping_after: Duration,
}

impl Drop for FollowedSocket {
    /// Ends the connection, which the copy a [`FollowStop`] holds would keep open.
    fn drop(&mut self) {
        let tcp = &self.socket.get_ref().sock;
        let _ = tcp.shutdown(std::net::Shutdown::Both);
    }
}

impl FollowedSocket {
    fn ping(&mut self) -> Result<(), LogError> {
        send_text(&mut self.socket, PING)?;
        self.pinged = true;
        if let Some(due) = &mut self.ping_due {
            *due = Instant::now() + self.ping_after;
        }
        Ok(())
    }
}

impl Follower {
    /// The `seq` of the last event handed out.
    #[cfg(test)]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// One try at [`Follow::next`], which reconnects where this fails.
    pub(super) fn read_frame(&mut self) -> Result<Followed, LogError> {
        let socket = match &mut self.socket {
            Some(socket) => socket,
            None => {
                if self.stop.is_stopped() {
                    return Err(LogError::Transport("the follow was stopped".into()));
                }
                let mut followed = FollowedSocket {
                    socket: self.log.socket_in(&self.round, &self.herd)?,
                    pinged: false,
                    ping_due: None,
                    ping_after: self.ping_after,
                };
                let tcp = &followed.socket.get_ref().sock;
                self.stop.closes(tcp.try_clone().map_err(transport)?);
                let mut follow = json!({"type": "follow", "cursor": self.cursor});
                if self.hosting {
                    follow["host"] = json!(true);
                }
                send(&mut followed.socket, &follow)?;
                let tcp = &followed.socket.get_ref().sock;
                tcp.set_read_timeout(Some(self.ping_after))
                    .map_err(transport)?;
                followed.ping_due = self.hosting.then(|| Instant::now() + self.ping_after);
                self.socket.insert(followed)
            }
        };
        loop {
            let heard = next_pinging(socket).and_then(|frame| expect(frame, &self.herd, None));
            let frame = self.log.heeding(heard)?;
            match frame["type"].as_str() {
                Some("event") => {
                    let seq = seq_of(&frame)?;
                    if seq <= self.cursor {
                        continue;
                    }
                    self.cursor = seq;
                    return Ok(Followed::Event(Event {
                        seq,
                        write_id: text_of(&frame, "write_id")?,
                        body: frame["body"].clone(),
                    }));
                }
                Some("caught_up") => return Ok(Followed::CaughtUp(self.cursor)),
                _ => return Err(unexpected(&frame)),
            }
        }
    }

    /// The next frame, or the herd's snapshot when compaction dropped the events still owed.
    fn read_frame_or_restart(&mut self) -> Result<Followed, LogError> {
        match self.read_frame() {
            Err(LogError::CursorCompacted { .. }) => {
                self.socket = None;
                let snapshot = self.log.snapshot(&self.herd)?;
                self.cursor = snapshot.cursor;
                Ok(Followed::Restarted(snapshot))
            }
            read => read,
        }
    }

    #[cfg(test)]
    pub fn pinging_after(self, ping_after: Duration) -> Self {
        Follower { ping_after, ..self }
    }

    /// Cuts the socket under the follower, as a network drop would.
    #[cfg(test)]
    pub fn drop_connection(&mut self) {
        if let Some(followed) = &self.socket {
            let _ = followed
                .socket
                .get_ref()
                .sock
                .shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Follow for Follower {
    /// Transport failures and unreadable frames reconnect; refusals, such as a cursor the log
    /// won't read after, come back as they are.
    fn next(&mut self) -> Result<Followed, LogError> {
        self.round = Round::default();
        let mut tries = 0;
        loop {
            match self.read_frame_or_restart() {
                Err(e) if e.may_pass() && tries < RECONNECT_TRIES && !self.stop.is_stopped() => {
                    self.socket = None;
                    tries += 1;
                    std::thread::sleep(RECONNECT_BACKOFF * tries);
                }
                Err(e) => {
                    self.socket = None;
                    return Err(e);
                }
                Ok(followed) => return Ok(followed),
            }
        }
    }

    fn stopped_by(&mut self, stop: &FollowStop) {
        self.stop = stop.clone();
    }
}

impl HerdLog for RemoteLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        let mut socket = self.open(herd, Some(write_id))?;
        self.heeding(write_on(&mut socket, herd, write_id, body))
    }

    fn batches<'a>(&'a self, herd: &'a str) -> Box<dyn Batches + 'a> {
        Box::new(OneSocket {
            log: self,
            herd,
            socket: None,
        })
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        let mut socket = self.socket(herd)?;
        send(&mut socket, &json!({"type": "follow", "cursor": cursor}))?;
        let mut events = Vec::new();
        loop {
            let frame = self.frame(&mut socket, herd)?;
            match frame["type"].as_str() {
                Some("event") => events.push(Event {
                    seq: seq_of(&frame)?,
                    write_id: text_of(&frame, "write_id")?,
                    body: frame["body"].clone(),
                }),
                Some("caught_up") => return Ok(events),
                _ => return Err(unexpected(&frame)),
            }
        }
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        let mut socket = self.socket(herd)?;
        send(&mut socket, &json!({"type": "snapshot"}))?;
        let frame = self.frame(&mut socket, herd)?;
        match frame["type"].as_str() {
            Some("snapshot") => Ok(Snapshot {
                cursor: frame["cursor"].as_u64().ok_or_else(|| unexpected(&frame))?,
                state: frame["state"].clone(),
            }),
            _ => Err(unexpected(&frame)),
        }
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.listing().map(|listing| listing.herds)
    }

    fn listing(&self) -> Result<Listing, LogError> {
        let (status, reply) = self.get("/v1/herds")?;
        if status != 200 {
            return self.heeding(Err(error_of(&reply, "", None)));
        }
        let herds = reply.get("herds").ok_or_else(|| unexpected(&reply))?;
        Ok(Listing {
            herds: serde_json::from_value(herds.clone()).map_err(undecodable)?,
            self_hosted: reply["self_hosted"] == json!(true),
            published_by: serde_json::from_value(reply["published_by"].clone()).unwrap_or_default(),
            published_by_you: serde_json::from_value(reply["published_by_you"].clone())
                .unwrap_or_default(),
            now: reply["now"]
                .as_str()
                .and_then(|now| humantime::parse_rfc3339(now).ok()),
        })
    }

    /// The socket doesn't carry compaction: a placement compacts its authority itself.
    fn compact(&self, _herd: &str, _through: u64) -> Result<(), LogError> {
        Err(LogError::Transport("compaction isn't on the socket".into()))
    }
}

/// Appends to `herd`'s log over one socket, opened at the first write and again after one fails.
struct OneSocket<'a> {
    log: &'a RemoteLog,
    herd: &'a str,
    socket: Option<Socket>,
}

impl Batches for OneSocket<'_> {
    fn append(&mut self, writes: &[Writes]) -> Vec<Result<Appended, LogError>> {
        let mut answers = vec![None; writes.len()];
        let ended = self.exchange(writes, &mut answers).err();
        if ended.is_some() {
            self.socket = None;
        }
        let unanswered = || Err(ended.clone().unwrap_or_else(|| transport("no answer")));
        let answers = answers.into_iter();
        answers.map(|a| a.unwrap_or_else(unanswered)).collect()
    }
}

impl OneSocket<'_> {
    /// Sends `writes` and fills in each one's answer, until all have one or the socket fails.
    fn exchange(
        &mut self,
        writes: &[Writes],
        answers: &mut [Option<Result<Appended, LogError>>],
    ) -> Result<(), LogError> {
        let socket = match &mut self.socket {
            Some(socket) => socket,
            None => {
                let first = writes.first().map(|write| &*write.id);
                let socket = self.log.open(self.herd, first)?;
                // Else the end of a batch waits for the authority to have the start of it.
                let tcp = &socket.get_ref().sock;
                tcp.set_nodelay(true).map_err(transport)?;
                self.socket.insert(socket)
            }
        };
        let ended = write_all_on(socket, self.herd, writes, answers);
        for answer in answers.iter().flatten() {
            let _ = self.log.heeding(answer.clone());
        }
        self.log.heeding(ended)
    }
}

/// An authority seen once, before any pairing, its certificate checked as
/// `join` requires before the code is asked for (D370).
pub struct Pairing {
    address: Address,
    certificate: Certificate,
}

impl Pairing {
    /// Connects and checks the certificate against `pin`, or without one
    /// through this machine's roots. A refusal never names the fingerprint
    /// the server presented, so it can't be pasted back as a pin.
    pub fn connect(address: Address, pin: Option<[u8; 32]>) -> Result<Self> {
        // Any certificate passes this config, so it can't prove a newly found address.
        let mut stream = tls_stream(&address, &client_config(None)?, &Round::without_lookup())?;
        shake_hands(&mut stream, address.io_timeout)?;
        let Some([leaf, intermediates @ ..]) = stream.conn.peer_certificates() else {
            anyhow::bail!("the authority showed no certificate");
        };
        let certificate = match pin {
            Some(pin) if fingerprint_of(leaf) == pin => Ok(Certificate::Pinned(pin)),
            Some(_) => Err(
                "its certificate isn't the one --pin names, so the code wasn't sent; \
                 check the pin against what `loopherd authority pair` printed on the authority's machine"
                    .to_string(),
            ),
            None => match trusted_roots() {
                Some(roots) => roots
                    .verify_server_cert(leaf, intermediates, &address.name, &[], UnixTime::now())
                    .map(|_| Certificate::Public)
                    .map_err(|e| e.to_string()),
                None => Err("this machine trusts no root certificates".to_string()),
            }
            .map_err(|why| {
                format!(
                    "its certificate doesn't chain to a root this machine trusts ({why}); \
                     run `loopherd authority pair` on the authority's machine, \
                     then the `loopherd authority join … --pin …` command it prints"
                )
            }),
        };
        stream.conn.send_close_notify();
        let _ = stream.conn.complete_io(&mut stream.sock);
        Ok(Pairing {
            address,
            certificate: certificate.map_err(anyhow::Error::msg)?,
        })
    }

    pub fn certificate(&self) -> Certificate {
        self.certificate
    }

    /// Trades `code` for a token paired as `device`, per `docs/protocol.md`'s `POST /v1/pair`.
    pub fn pair(self, code: &str, device: &str) -> Result<String, Refusal> {
        let body = json!({ "code": code, "device": device }).to_string();
        let request = format!(
            "POST /v1/pair HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.address.host_port,
            body.len()
        );
        let checked = client_config(Some(self.certificate)).map_err(Refusal::transport)?;
        let mut stream =
            tls_stream(&self.address, &checked, &Round::default()).map_err(Refusal::transport)?;
        let (status, reply) = exchange(&mut stream, &request).map_err(Refusal::transport)?;
        match (status, reply["token"].as_str()) {
            (200, Some(token)) => Ok(token.to_string()),
            _ => Err(Refusal {
                code: reply["code"].as_str().unwrap_or("transport").to_string(),
                message: reply["message"]
                    .as_str()
                    .map_or_else(|| format!("HTTP {status}"), str::to_string),
            }),
        }
    }
}

/// An authority's refusal: its stable `code` and human `message`, or `transport` when none was heard.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub message: String,
}

impl Refusal {
    pub fn transport(error: impl std::fmt::Display) -> Self {
        Refusal {
            code: "transport".to_string(),
            message: format!("{error:#}"),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for Refusal {}

/// A client checking the server's certificate as `certificate` says, or, with none, accepting whichever it shows.
fn client_config(certificate: Option<Certificate>) -> Result<Arc<ClientConfig>> {
    let provider = provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let fingerprint = match certificate {
        Some(Certificate::Public) => {
            let roots = trusted_roots().context("this machine trusts no root certificates")?;
            return Ok(Arc::new(
                builder.with_webpki_verifier(roots).with_no_client_auth(),
            ));
        }
        Some(Certificate::Pinned(pin)) => Some(pin),
        None => None,
    };
    let tls = builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            fingerprint,
            provider,
        }));
    Ok(Arc::new(tls.with_no_client_auth()))
}

/// The machine's trusted roots, or `SSL_CERT_FILE`'s and `SSL_CERT_DIR`'s when set; `None` when there are none.
fn trusted_roots() -> Option<Arc<WebPkiServerVerifier>> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .ok()
}

/// Connects to the first kept address that answers. When none does, looks the
/// host up again, once a `round`, and keeps the first new address whose
/// handshake shows the certificate `tls` asks for; until one does, the kept ones stay.
/// The new addresses share the time one read may wait, so that however many a
/// lookup names, the kept ones are soon tried again.
fn tls_stream(
    address: &Address,
    tls: &Arc<ClientConfig>,
    round: &Round,
) -> Result<Stream, LogError> {
    let kept = address.sockets();
    let mut failed = match connect_to_any(&kept, CONNECT_TIMEOUT) {
        Ok(tcp) => return tls_over(tcp, address, tls),
        Err(e) => transport(e),
    };
    let found = address.found_beside(&kept, round);
    let share = address.io_timeout / u32::try_from(found.len().max(1)).unwrap_or(u32::MAX);
    for socket in found {
        match proven_stream(socket, address, tls, share) {
            Ok(stream) => {
                address.keep(socket);
                return Ok(stream);
            }
            Err(e) => failed = e,
        }
    }
    Err(failed)
}

/// A stream to `socket` whose handshake is done `within` that time, so its certificate passed `tls`.
fn proven_stream(
    socket: SocketAddr,
    address: &Address,
    tls: &Arc<ClientConfig>,
    within: Duration,
) -> Result<Stream, LogError> {
    let tcp = connect_to_any(&[socket], within.min(CONNECT_TIMEOUT)).map_err(transport)?;
    let mut stream = tls_over(tcp, address, tls)?;
    shake_hands(&mut stream, within).map_err(|e| e.downcast().unwrap_or_else(transport))?;
    Ok(stream)
}

fn tls_over(
    tcp: TcpStream,
    address: &Address,
    tls: &Arc<ClientConfig>,
) -> Result<Stream, LogError> {
    tcp.set_read_timeout(Some(address.io_timeout))
        .map_err(transport)?;
    tcp.set_write_timeout(Some(address.io_timeout))
        .map_err(transport)?;
    let conn = ClientConnection::new(tls.clone(), address.name.clone()).map_err(transport)?;
    Ok(StreamOwned::new(conn, tcp))
}

/// Connects to the first of `sockets` that answers within `timeout`, or fails with the last one's error.
fn connect_to_any(sockets: &[SocketAddr], timeout: Duration) -> std::io::Result<TcpStream> {
    let mut outcome = Err(std::io::ErrorKind::AddrNotAvailable.into());
    for socket in sockets {
        outcome = retry_port_clashes(
            || TcpStream::connect_timeout(socket, timeout),
            CONNECT_BACKOFF,
        );
        if outcome.is_ok() {
            break;
        }
    }
    outcome
}

/// Finishes the handshake, all of it within `bound`. Success means the
/// certificate passed the stream's config.
fn shake_hands(stream: &mut Stream, bound: Duration) -> Result<()> {
    let (read_timeout, write_timeout) = (stream.sock.read_timeout()?, stream.sock.write_timeout()?);
    let mut bounded = Bounded {
        sock: &mut stream.sock,
        until: Instant::now() + bound,
        heard: false,
    };
    let outcome = stream.conn.complete_io(&mut bounded);
    let heard = bounded.heard;
    match outcome {
        // `complete_io` doesn't promise that `Ok` means a finished handshake.
        Ok(_) if stream.conn.is_handshaking() => Err(closed_during_handshake().into()),
        Ok(_) => {
            stream.sock.set_read_timeout(read_timeout)?;
            stream.sock.set_write_timeout(write_timeout)?;
            Ok(())
        }
        Err(e) if is_timeout(&e) && heard => Err(transport(format!(
            "it didn't finish the TLS handshake within {bound:?}"
        ))
        .into()),
        Err(e) if is_timeout(&e) => {
            Err(transport("it accepted the connection but never answered").into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(closed_during_handshake().into())
        }
        Err(e) => Err(e.into()),
    }
}

fn closed_during_handshake() -> LogError {
    transport("it closed the connection during the TLS handshake")
}

/// A socket whose reads and writes all end by `until`, however little each one
/// brings. Out of time is always `TimedOut`: rustls's `complete_io` takes a
/// `WouldBlock` after some bytes as `Ok`, with the handshake unfinished.
struct Bounded<'a> {
    sock: &'a mut TcpStream,
    until: Instant,
    /// Whether the peer sent anything.
    heard: bool,
}

impl Bounded<'_> {
    fn left(&self) -> std::io::Result<Option<Duration>> {
        match self.until.saturating_duration_since(Instant::now()) {
            Duration::ZERO => Err(std::io::ErrorKind::TimedOut.into()),
            left => Ok(Some(left)),
        }
    }
}

fn as_timed_out(error: std::io::Error) -> std::io::Error {
    match is_timeout(&error) {
        true => std::io::ErrorKind::TimedOut.into(),
        false => error,
    }
}

impl Read for Bounded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // macOS refuses a timeout on a socket the peer reset; the read itself then says so.
        let _ = self.sock.set_read_timeout(self.left()?);
        let read = self.sock.read(buf).map_err(as_timed_out)?;
        self.heard |= read > 0;
        Ok(read)
    }
}

impl Write for Bounded<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.sock.set_write_timeout(self.left()?);
        self.sock.write(buf).map_err(as_timed_out)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sock.flush()
    }
}

/// A socket's read or write timeout is `WouldBlock` on Unix and `TimedOut` on Windows.
fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// The error of an authority that let a read or write wait all of `bound` (D430).
fn unanswered(bound: Duration) -> LogError {
    transport(format!("it didn't answer within {bound:?}"))
}

/// A WebSocket's `error`, whose reads or writes wait at most `bound`.
fn socket_error(error: tungstenite::Error, bound: Duration) -> LogError {
    match error {
        tungstenite::Error::Io(e) if is_timeout(&e) => unanswered(bound),
        other => transport(other),
    }
}

/// Sends one HTTP request and reads the reply to the end: its status and JSON body.
/// An authority that stalls meanwhile is a [`LogError::Transport`] (D430).
pub(super) fn exchange(stream: &mut Stream, request: &str) -> Result<(u16, Value)> {
    let bound = stream.sock.read_timeout()?.unwrap_or(IO_TIMEOUT);
    let stalled = |e: std::io::Error| match is_timeout(&e) {
        true => unanswered(bound).into(),
        false => anyhow::Error::from(e),
    };
    stream.write_all(request.as_bytes()).map_err(stalled)?;
    let mut raw = Vec::new();
    match stream.read_to_end(&mut raw) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
        Err(e) => return Err(stalled(e)),
    }
    let status = std::str::from_utf8(&raw)
        .ok()
        .and_then(|text| text.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("no HTTP status"))?;
    let reply = serde_json::from_slice(http_body(&raw)?)?;
    Ok((status, reply))
}

/// Windows can hand a new connection a local port still held by a closed one (WSAEADDRINUSE); nothing was sent, so trying again is safe.
fn retry_port_clashes<T>(
    mut connect: impl FnMut() -> std::io::Result<T>,
    backoff: Duration,
) -> std::io::Result<T> {
    let mut tries = 1;
    loop {
        match connect() {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < CONNECT_TRIES => {
                std::thread::sleep(backoff * tries);
                tries += 1;
            }
            outcome => return outcome,
        }
    }
}

fn log_path(herd: &str) -> String {
    let encoded: String = herd
        .bytes()
        .map(
            |byte| match byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                true => (byte as char).to_string(),
                false => format!("%{byte:02X}"),
            },
        )
        .collect();
    format!("/v1/herds/{encoded}/log")
}

/// Appends to `herd`'s log over `socket`, already open to it, and waits for the ack.
pub(super) fn write_on(
    socket: &mut Socket,
    herd: &str,
    write_id: &str,
    body: Value,
) -> Result<Appended, LogError> {
    send(
        socket,
        &json!({"type": "write", "write_id": write_id, "body": body}),
    )?;
    loop {
        let frame = next(socket)?;
        if frame["type"] != "event" {
            return appended(frame, herd, write_id);
        }
    }
}

/// Appends `writes` to `herd`'s log over `socket`, all sent before any answer is waited for.
fn write_all_on(
    socket: &mut Socket,
    herd: &str,
    writes: &[Writes],
    answers: &mut [Option<Result<Appended, LogError>>],
) -> Result<(), LogError> {
    let bound = socket.get_ref().sock.write_timeout().map_err(transport)?;
    let bound = bound.unwrap_or(IO_TIMEOUT);
    for write in writes {
        let frame = json!({"type": "write", "write_id": write.id, "body": write.body});
        socket
            .write(Message::text(frame.to_string()))
            .map_err(|e| socket_error(e, bound))?;
    }
    socket.flush().map_err(|e| socket_error(e, bound))?;
    while answers.iter().any(Option::is_none) {
        let frame = next(socket)?;
        if frame["type"] == "event" {
            continue;
        }
        let id = frame["write_id"].as_str().unwrap_or_default();
        let Some(at) = writes.iter().position(|write| write.id == id) else {
            // An error that names no write is about the client or the socket.
            return Err(expect(frame, herd, None).map_or_else(|e| e, |frame| unexpected(&frame)));
        };
        answers[at] = Some(appended(frame, herd, &writes[at].id));
    }
    Ok(())
}

/// What `frame`, the answer to the write `write_id`, says became of it.
fn appended(frame: Value, herd: &str, write_id: &str) -> Result<Appended, LogError> {
    let frame = expect(frame, herd, Some(write_id))?;
    match frame["type"].as_str() {
        Some("ack") if frame["duplicate"] == json!(true) => {
            Ok(Appended::Duplicate(seq_of(&frame)?))
        }
        Some("ack") => Ok(Appended::New(seq_of(&frame)?)),
        _ => Err(unexpected(&frame)),
    }
}

fn send(socket: &mut Socket, frame: &Value) -> Result<(), LogError> {
    send_text(socket, &frame.to_string())
}

fn send_text(socket: &mut Socket, text: &str) -> Result<(), LogError> {
    let bound = socket.get_ref().sock.write_timeout().map_err(transport)?;
    socket
        .send(Message::text(text))
        .map_err(|e| socket_error(e, bound.unwrap_or(IO_TIMEOUT)))
}

fn next(socket: &mut Socket) -> Result<Value, LogError> {
    let bound = socket.get_ref().sock.read_timeout().map_err(transport)?;
    let bound = bound.unwrap_or(IO_TIMEOUT);
    loop {
        let message = socket.read().map_err(|e| socket_error(e, bound))?;
        if let Some(frame) = frame_of(message)? {
            return Ok(frame);
        }
    }
}

/// The next frame that answers no ping. A socket silent for its read timeout
/// is pinged; one that stays silent for another fails, as a dead one does.
/// A host's is also pinged whenever its ping is due, however much it hears, so
/// an authority that sends no pings can tell a dead host from a quiet one.
fn next_pinging(followed: &mut FollowedSocket) -> Result<Value, LogError> {
    let mut awaiting_answer = false;
    loop {
        if let Some(due) = followed.ping_due {
            let mut left = due.saturating_duration_since(Instant::now());
            if left.is_zero() {
                followed.ping()?;
                awaiting_answer = true;
                left = followed.ping_after;
            }
            let tcp = &followed.socket.get_ref().sock;
            tcp.set_read_timeout(Some(left)).map_err(transport)?;
        }
        match followed.socket.read() {
            Err(tungstenite::Error::Io(e)) if is_timeout(&e) && !awaiting_answer => {
                followed.ping()?;
                awaiting_answer = true;
            }
            Err(e) => return Err(socket_error(e, followed.ping_after)),
            Ok(message) => {
                awaiting_answer = false;
                match frame_of(message)? {
                    Some(frame) if !(followed.pinged && answers_ping(&frame)) => return Ok(frame),
                    _ => {}
                }
            }
        }
    }
}

/// Whether `frame` answers a text ping: a `pong`, or the `bad_message` of a `serve` from before text pings.
fn answers_ping(frame: &Value) -> bool {
    frame["type"] == "pong" || (frame["type"] == "error" && frame["code"] == "bad_message")
}

/// The JSON frame `message` carries, or `None` for a WebSocket ping or pong.
fn frame_of(message: Message) -> Result<Option<Value>, LogError> {
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str())
            .map(Some)
            .map_err(undecodable),
        Message::Close(close) => Err(closed(close)),
        _ => Ok(None),
    }
}

/// The error a socket closed with `close` ends in: the one its code names
/// when it turns the client away, in case no frame said so before it.
fn closed(close: Option<CloseFrame>) -> LogError {
    let code = close.as_ref().map(|close| u16::from(close.code));
    let code = match code {
        Some(ACCOUNT_SUSPENDED) => "account_suspended",
        Some(SERVICE_PAUSED) => "service_paused",
        _ => return LogError::Transport("the authority closed the socket".into()),
    };
    error_of(&json!({ "code": code }), "", None)
}

/// The frame itself, or the error it carries, as the `LogError` the server meant.
fn expect(frame: Value, herd: &str, write_id: Option<&str>) -> Result<Value, LogError> {
    match frame["type"].as_str() {
        Some("error") => Err(error_of(&frame, herd, write_id)),
        _ => Ok(frame),
    }
}

fn error_of(frame: &Value, herd: &str, write_id: Option<&str>) -> LogError {
    let message = frame["message"].as_str().unwrap_or_default().to_string();
    let write_id = write_id.unwrap_or_default().to_string();
    match frame["code"].as_str().unwrap_or_default() {
        "bad_herd_name" => match frame["held"].as_str() {
            Some(held) => LogError::CaseTwin {
                herd: herd.to_string(),
                held: held.to_string(),
            },
            None => LogError::BadHerdName(herd.to_string()),
        },
        "unknown_herd" => LogError::UnknownHerd(herd.to_string()),
        "bad_write_id" => LogError::BadWriteId(write_id),
        "write_id_reused" => LogError::WriteIdReused(write_id),
        "quota_exceeded" => LogError::QuotaExceeded { write_id, message },
        "rate_limited" => LogError::RateLimited {
            write_id,
            retry_after_ms: frame["retry_after_ms"].as_u64().unwrap_or_default(),
        },
        "account_suspended" => LogError::AccountSuspended { message },
        "service_paused" => LogError::ServicePaused {
            message,
            retry_after_ms: paused_wait_ms(frame["retry_after_ms"].as_u64()),
        },
        "cursor_ahead" => LogError::CursorAhead {
            cursor: frame["cursor"].as_u64().unwrap_or_default(),
            head: frame["head"].as_u64().unwrap_or_default(),
        },
        "cursor_compacted" => LogError::CursorCompacted {
            cursor: frame["cursor"].as_u64().unwrap_or_default(),
            compacted: frame["compacted"].as_u64().unwrap_or_default(),
        },
        "host_not_connected" => {
            let host = frame["host"].as_str().unwrap_or_default().into();
            match frame["out_of_date"] == true {
                true => LogError::HostOutOfDate(host),
                false => LogError::HostNotConnected(host),
            }
        }
        "internal" => LogError::Internal(message),
        code => LogError::Transport(format!("{code}: {message}")),
    }
}

fn handshake_error(
    error: HandshakeError<ClientHandshake<Stream>>,
    bound: Duration,
    herd: &str,
    write_id: Option<&str>,
) -> LogError {
    match error {
        HandshakeError::Failure(tungstenite::Error::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            match serde_json::from_slice::<Value>(body) {
                Ok(frame) => error_of(&frame, herd, write_id),
                Err(_) => LogError::Transport(format!("HTTP {}", response.status())),
            }
        }
        // How tungstenite reports a `WouldBlock`, which on this blocking socket is its timeout.
        HandshakeError::Interrupted(_) => unanswered(bound),
        HandshakeError::Failure(error) => socket_error(error, bound),
    }
}

fn seq_of(frame: &Value) -> Result<u64, LogError> {
    frame["seq"].as_u64().ok_or_else(|| unexpected(frame))
}

fn text_of(frame: &Value, key: &str) -> Result<String, LogError> {
    frame[key]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| unexpected(frame))
}

fn unexpected(frame: &Value) -> LogError {
    undecodable(format!("unexpected frame {frame}"))
}

fn undecodable(e: impl std::fmt::Display) -> LogError {
    LogError::Undecodable(e.to_string())
}

fn transport(e: impl std::fmt::Display) -> LogError {
    LogError::Transport(e.to_string())
}

/// The body of an HTTP response, after its head, or the whole of it if the head is broken.
fn http_body(raw: &[u8]) -> Result<&[u8]> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("no HTTP head"))?;
    Ok(&raw[split + 4..])
}

/// Accepts only the certificate with this fingerprint, or, with none yet, whichever the server shows.
#[derive(Debug)]
struct Pinned {
    fingerprint: Option<[u8; 32]>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .fingerprint
            .is_none_or(|pin| fingerprint_of(end_entity) == pin)
        {
            true => Ok(ServerCertVerified::assertion()),
            false => Err(rustls::Error::General(
                "the server's certificate isn't the paired one".into(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind, Result};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
    use std::time::Duration;
    #[cfg(target_os = "linux")]
    use std::{net::TcpStream, os::fd::AsRawFd, time::Instant};

    #[cfg(target_os = "linux")]
    use super::Pairing;
    use super::{
        Address, CONNECT_TRIES, Round, client_config, retry_port_clashes, shake_hands, tls_stream,
    };

    /// Retries a connect that fails `failures` times with `kind`, then succeeds; returns the outcome and the tries made.
    fn retried(failures: u32, kind: ErrorKind) -> (Result<()>, u32) {
        let mut tries = 0;
        let outcome = retry_port_clashes(
            || {
                tries += 1;
                match tries <= failures {
                    true => Err(Error::from(kind)),
                    false => Ok(()),
                }
            },
            Duration::ZERO,
        );
        (outcome, tries)
    }

    #[test]
    fn a_connect_that_clashes_on_its_local_port_is_retried() {
        let (outcome, tries) = retried(3, ErrorKind::AddrInUse);
        assert!(outcome.is_ok());
        assert_eq!(tries, 4);
    }

    #[test]
    fn a_connect_that_keeps_clashing_gives_up() {
        let (outcome, tries) = retried(u32::MAX, ErrorKind::AddrInUse);
        assert_eq!(outcome.unwrap_err().kind(), ErrorKind::AddrInUse);
        assert_eq!(tries, CONNECT_TRIES);
    }

    #[test]
    fn a_refused_connect_is_not_retried() {
        let (outcome, tries) = retried(u32::MAX, ErrorKind::ConnectionRefused);
        assert_eq!(outcome.unwrap_err().kind(), ErrorKind::ConnectionRefused);
        assert_eq!(tries, 1);
    }

    /// A listener whose queue of unaccepted connections is full, so Linux
    /// drops each new connect's packets as a firewall would. The stream
    /// holds the queue's one place.
    #[cfg(target_os = "linux")]
    fn unanswering_listener() -> (TcpListener, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let queued = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        wait_until_queued(&listener);
        (listener, queued)
    }

    /// A connect can return before the kernel queues its connection, and until then the queue has room for another.
    #[cfg(target_os = "linux")]
    fn wait_until_queued(listener: &TcpListener) {
        let mut waiting = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut waiting, 1, 10_000) }, 1);
    }

    #[test]
    fn an_authority_that_accepts_but_never_answers_is_unreachable() {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap().into();
        let mut stream =
            tls_stream(&address, &client_config(None).unwrap(), &Round::default()).unwrap();
        assert_eq!(
            shake_hands(&mut stream, Duration::from_millis(50))
                .unwrap_err()
                .to_string(),
            "the authority is unreachable: it accepted the connection but never answered"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_connect_that_is_never_answered_gives_up_within_the_bound() {
        let (listener, _queued) = unanswering_listener();
        let started = Instant::now();
        let error = Pairing::connect(listener.local_addr().unwrap().into(), None)
            .err()
            .unwrap();
        let waited = started.elapsed();
        assert_eq!(
            error.to_string(),
            "the authority is unreachable: connection timed out"
        );
        assert!(waited < Duration::from_secs(10), "waited {waited:?}");
    }

    /// Nothing can listen on port 0. WSL2's mirrored networking drops connects to closed ports of 127.0.0.1, but refuses 127.0.0.2's.
    const REFUSING: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 0);

    fn resolving_to(sockets: &[SocketAddr]) -> Address {
        Address::at("localhost:443", sockets.to_vec()).unwrap()
    }

    #[test]
    fn a_connect_whose_first_address_refuses_reaches_the_second() {
        let serving = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = serving.local_addr().unwrap();
        let address = resolving_to(&[REFUSING, second]);
        let stream =
            tls_stream(&address, &client_config(None).unwrap(), &Round::default()).unwrap();
        assert_eq!(stream.sock.peer_addr().unwrap(), second);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_connect_whose_first_address_never_answers_reaches_the_second() {
        let (unanswering, _queued) = unanswering_listener();
        let serving = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = serving.local_addr().unwrap();
        let address = resolving_to(&[unanswering.local_addr().unwrap(), second]);
        let stream =
            tls_stream(&address, &client_config(None).unwrap(), &Round::default()).unwrap();
        assert_eq!(stream.sock.peer_addr().unwrap(), second);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_connect_that_fails_at_every_address_reports_the_last_error() {
        let (unanswering, _queued) = unanswering_listener();
        let address = resolving_to(&[unanswering.local_addr().unwrap(), REFUSING]);
        let error = tls_stream(&address, &client_config(None).unwrap(), &Round::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("refused"), "{error}");
    }
}
