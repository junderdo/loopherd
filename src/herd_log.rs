//! A herd's event log, the core of the authority wire contract in
//! `docs/protocol.md`: the log orders each herd's writes, numbers them from 1,
//! applies a write ID at most once, and serves events after a cursor or as a
//! snapshot to follow from.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use serde_json::Value;

/// The longest write ID a log takes, in bytes.
pub const MAX_WRITE_ID: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    pub write_id: String,
    pub body: Value,
}

/// A herd's state folded up to `cursor`, the last event it includes.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub cursor: u64,
    pub state: Value,
}

/// A [`Snapshot`] still sharing its state with the log it came from.
pub struct SharedSnapshot {
    cursor: u64,
    state: Arc<Value>,
}

impl SharedSnapshot {
    pub fn into_owned(self) -> Snapshot {
        Snapshot {
            cursor: self.cursor,
            state: Arc::unwrap_or_clone(self.state),
        }
    }
}

/// Folds one event into a herd's state, which starts as `null`.
pub type Fold = fn(&mut Value, &Event);

/// A herd's state as the array of its event bodies, in `seq` order.
#[cfg(test)]
pub fn bodies(state: &mut Value, event: &Event) {
    match state {
        Value::Array(list) => list.push(event.body.clone()),
        _ => *state = serde_json::json!([event.body]),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appended {
    New(u64),
    /// The write ID was already applied, at this sequence number; nothing changed.
    Duplicate(u64),
}

/// An event to append, under the write ID it keeps however often it is sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Write {
    pub id: String,
    pub body: Value,
}

/// One herd's log, appended to several events at a time.
pub trait Batches {
    /// Sends `writes` together, without waiting for an answer in between, and
    /// returns what became of each, in order. One that got no answer, and so
    /// may have landed, has the error that ended the connection. Any past the
    /// last one returned weren't sent.
    fn append(&mut self, writes: &[Write]) -> Vec<Result<Appended, LogError>>;
}

/// [`Batches`] of a log that takes one event at a time, each once the one before landed.
struct OneByOne<'a, L: HerdLog + ?Sized> {
    log: &'a L,
    herd: &'a str,
}

impl<L: HerdLog + ?Sized> Batches for OneByOne<'_, L> {
    fn append(&mut self, writes: &[Write]) -> Vec<Result<Appended, LogError>> {
        let mut answers = vec![];
        for write in writes {
            answers.push(self.log.append(self.herd, &write.id, write.body.clone()));
            if answers.last().is_some_and(Result::is_err) {
                break;
            }
        }
        answers
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogError {
    BadHerdName(String),
    /// `herd` differs only in case from `held`, a herd the log already holds; sent as `bad_herd_name`.
    CaseTwin {
        herd: String,
        held: String,
    },
    BadWriteId(String),
    UnknownHerd(String),
    CursorAhead {
        cursor: u64,
        head: u64,
    },
    /// The events after `cursor` up to `compacted` were folded into the snapshot and dropped.
    CursorCompacted {
        cursor: u64,
        compacted: u64,
    },
    WriteIdReused(String),
    /// The write would take its account or herd over a cap; retrying it is refused alike.
    QuotaExceeded {
        write_id: String,
        message: String,
    },
    /// The write came faster than the authority takes them; send it again
    /// under the same write ID after `retry_after_ms`.
    RateLimited {
        write_id: String,
        retry_after_ms: u64,
    },
    /// The authority turns away every request of this client's account until its suspension is lifted.
    AccountSuspended {
        message: String,
    },
    /// The authority turns away every client; try again after `retry_after_ms`.
    ServicePaused {
        message: String,
        retry_after_ms: u64,
    },
    /// A request addressed to this host label was refused: no socket of that
    /// device follows the herd as its host, so nothing would run it.
    HostNotConnected(String),
    /// Refused as [`LogError::HostNotConnected`] is, and sent under its code,
    /// but this host still publishes the herd, so its loopherd looks too old
    /// to take requests.
    HostOutOfDate(String),
    /// The authority failed to store the write; the client retries with the same write ID.
    Internal(String),
    /// The authority couldn't be reached, or refused the client. Never sent on the wire.
    Transport(String),
    /// The authority answered with something this client can't read, as asking
    /// it again would. Never sent on the wire.
    Undecodable(String),
}

impl LogError {
    /// The error's `code` on the wire.
    pub fn code(&self) -> &'static str {
        match self {
            LogError::BadHerdName(_) | LogError::CaseTwin { .. } => "bad_herd_name",
            LogError::BadWriteId(_) => "bad_write_id",
            LogError::UnknownHerd(_) => "unknown_herd",
            LogError::CursorAhead { .. } => "cursor_ahead",
            LogError::CursorCompacted { .. } => "cursor_compacted",
            LogError::WriteIdReused(_) => "write_id_reused",
            LogError::QuotaExceeded { .. } => "quota_exceeded",
            LogError::RateLimited { .. } => "rate_limited",
            LogError::AccountSuspended { .. } => "account_suspended",
            LogError::ServicePaused { .. } => "service_paused",
            LogError::HostNotConnected(_) | LogError::HostOutOfDate(_) => "host_not_connected",
            LogError::Internal(_) => "internal",
            LogError::Transport(_) => "transport",
            LogError::Undecodable(_) => "undecodable",
        }
    }

    /// Whether the authority refused the client itself for now, not what it
    /// asked: it applied nothing, and will answer again once that is lifted.
    pub fn turned_away(&self) -> bool {
        matches!(
            self,
            LogError::AccountSuspended { .. } | LogError::ServicePaused { .. }
        )
    }

    /// Whether a new connection may get past it, as after one that was lost.
    pub fn may_pass(&self) -> bool {
        matches!(self, LogError::Transport(_) | LogError::Undecodable(_))
    }

    /// Whether the authority refused the write as one this device may not make.
    pub fn forbidden(&self) -> bool {
        matches!(self, LogError::Transport(message) if message.starts_with("forbidden:"))
    }
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            LogError::BadHerdName(herd) => write!(f, "{herd:?} is not a herd name"),
            LogError::CaseTwin { herd, held } => write!(
                f,
                "{herd:?} differs only in case from the herd {held:?}, which this authority holds"
            ),
            LogError::BadWriteId(id) => write!(
                f,
                "{id:?} is not a write ID: 1 to {MAX_WRITE_ID} printable ASCII characters, no spaces"
            ),
            LogError::UnknownHerd(herd) => write!(f, "no herd {herd:?} on this authority"),
            LogError::CursorAhead { cursor, head } => {
                write!(f, "cursor {cursor} is past the log's last event, {head}")
            }
            LogError::CursorCompacted { cursor, compacted } => write!(
                f,
                "cursor {cursor} is before the log's compaction at {compacted}; start again from a snapshot"
            ),
            LogError::WriteIdReused(id) => {
                write!(
                    f,
                    "write ID {id:?} was already applied with a different body"
                )
            }
            LogError::QuotaExceeded { write_id, message } => write!(
                f,
                "the authority refused {} with quota_exceeded: {message}",
                refused(write_id)
            ),
            LogError::RateLimited {
                write_id,
                retry_after_ms,
            } => write!(
                f,
                "the authority refused {} with rate_limited; retry after {retry_after_ms} ms",
                refused(write_id)
            ),
            LogError::AccountSuspended { message } => write!(
                f,
                "account suspended: the authority refuses this account until that is lifted{}",
                said(message)
            ),
            LogError::ServicePaused {
                message,
                retry_after_ms,
            } => write!(
                f,
                "service paused: the authority refuses every client for now; try again in {} s{}",
                retry_after_ms.div_ceil(1000),
                said(message)
            ),
            LogError::HostNotConnected(host) => write!(f, "host {host} is not connected"),
            LogError::HostOutOfDate(host) => write!(
                f,
                "host {host} looks out of date: it publishes this herd but takes no requests; update loopherd there and restart its `loopherd host`"
            ),
            LogError::Internal(message) => write!(f, "the authority failed: {message}"),
            LogError::Transport(message) => write!(f, "the authority is unreachable: {message}"),
            LogError::Undecodable(message) => {
                write!(f, "the authority sent what can't be decoded: {message}")
            }
        }
    }
}

/// What a refusal refused: the write it names, or the connection when it names none.
fn refused(write_id: &str) -> String {
    match write_id.is_empty() {
        true => "the connection".to_string(),
        false => format!("write {write_id:?}"),
    }
}

/// An authority's own words after ours, when it gave any.
fn said(message: &str) -> String {
    match message.is_empty() {
        true => String::new(),
        false => format!(" ({message})"),
    }
}

impl std::error::Error for LogError {}

/// Each herd's log on one authority. A herd's log exists from its first append.
pub trait HerdLog: Send + Sync {
    /// Appends `body` as `herd`'s next event, unless `write_id` was applied
    /// to `herd` before: then the same body (equal JSON values, any key
    /// order) is a [`Appended::Duplicate`] and a different one is
    /// [`LogError::WriteIdReused`].
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError>;
    /// What appends many events to `herd`'s log, each as [`Self::append`] does.
    fn batches<'a>(&'a self, herd: &'a str) -> Box<dyn Batches + 'a> {
        Box::new(OneByOne { log: self, herd })
    }
    /// `herd`'s events after `cursor`, in order; cursor 0 reads from the start.
    /// A cursor before the last compaction is [`LogError::CursorCompacted`].
    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError>;
    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError>;
    /// The names of the herds that have a log, sorted.
    fn herds(&self) -> Result<Vec<String>, LogError>;
    /// [`Self::herds`], with whether the authority says a machine serves it.
    fn listing(&self) -> Result<Listing, LogError> {
        Ok(Listing {
            herds: self.herds()?,
            self_hosted: false,
            published_by: BTreeMap::new(),
            published_by_you: None,
            now: None,
        })
    }
    /// Folds `herd`'s events up to `through` into its stored snapshot and
    /// drops them. Numbering, snapshots and write-ID dedupe are unchanged;
    /// only reads after a cursor below `through` are refused. A `through` at
    /// or below an earlier compaction changes nothing.
    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError>;
}

/// The herds on an authority, as it lists them.
pub struct Listing {
    pub herds: Vec<String>,
    /// Whether a machine's own `serve` is the authority, rather than a cloud one.
    pub self_hosted: bool,
    /// The device publishing each herd that the authority's own machine doesn't, where it says.
    pub published_by: BTreeMap<String, String>,
    /// The herds published by a device of this device's person; `None` from an authority that doesn't say.
    pub published_by_you: Option<BTreeSet<String>>,
    /// The authority's clock as it answered, where it says.
    pub now: Option<SystemTime>,
}

/// What a [`Follow`] read next.
#[derive(Debug, PartialEq)]
pub enum Followed {
    Event(Event),
    /// Every event appended so far has been read, through this cursor.
    CaughtUp(u64),
    /// The events after the cursor were compacted away: the herd's state is
    /// this snapshot instead, and following goes on after its cursor.
    Restarted(Snapshot),
}

/// One herd's log followed after a cursor, as the socket's `follow` serves it.
pub trait Follow: Send {
    /// The next event or catch-up, blocking until one comes.
    fn next(&mut self) -> Result<Followed, LogError>;

    /// Ends this follow once `stop` is, even while [`Follow::next`] blocks.
    fn stopped_by(&mut self, _stop: &FollowStop) {}
}

/// Stops a [`Follow`] from another thread.
#[derive(Clone, Default)]
pub struct FollowStop(Arc<Mutex<Stopping>>);

#[derive(Default)]
struct Stopping {
    stopped: bool,
    /// The follow's open connection.
    connection: Option<std::net::TcpStream>,
}

impl FollowStop {
    /// Stops the follow, closing its connection, so the authority no longer counts it.
    pub fn stop(&self) {
        let mut stopping = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        stopping.stopped = true;
        if let Some(connection) = stopping.connection.take() {
            let _ = connection.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn is_stopped(&self) -> bool {
        let stopping = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        stopping.stopped
    }

    /// Has a stop close `connection`, at once when it came already.
    pub fn closes(&self, connection: std::net::TcpStream) {
        let mut stopping = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match stopping.stopped {
            true => drop(connection.shutdown(std::net::Shutdown::Both)),
            false => stopping.connection = Some(connection),
        }
    }
}

/// A log held in this process's memory.
pub struct InProcessLog {
    fold: Fold,
    herds: Mutex<BTreeMap<String, Herd>>,
}

struct Herd {
    /// The events after `compacted`.
    events: Vec<Event>,
    compacted: u64,
    applied: HashMap<String, u64>,
    /// Compacted writes' bodies, so a retry of one is still compared.
    compacted_bodies: HashMap<String, Value>,
    state: Arc<Value>,
}

impl Herd {
    fn head(&self) -> u64 {
        self.compacted + self.events.len() as u64
    }

    fn body_of(&self, write_id: &str, seq: u64) -> &Value {
        match seq <= self.compacted {
            true => &self.compacted_bodies[write_id],
            false => &self.events[(seq - self.compacted) as usize - 1].body,
        }
    }
}

impl InProcessLog {
    pub fn new(fold: Fold) -> Self {
        InProcessLog {
            fold,
            herds: Mutex::default(),
        }
    }

    /// `herd`'s cursor and state without copying the state, so a caller
    /// copies it holding no lock that writers wait on.
    pub fn shared_snapshot(&self, herd: &str) -> Result<SharedSnapshot, LogError> {
        check_herd(herd)?;
        let herds = self.herds.lock().unwrap();
        let log = herds
            .get(herd)
            .ok_or_else(|| LogError::UnknownHerd(herd.into()))?;
        Ok(SharedSnapshot {
            cursor: log.head(),
            state: log.state.clone(),
        })
    }
}

impl HerdLog for InProcessLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        check_herd(herd)?;
        check_write_id(write_id)?;
        let mut herds = self.herds.lock().unwrap();
        let log = herds.entry(herd.to_string()).or_insert_with(|| Herd {
            events: vec![],
            compacted: 0,
            compacted_bodies: HashMap::new(),
            applied: HashMap::new(),
            state: Arc::default(),
        });
        if let Some(&seq) = log.applied.get(write_id) {
            return match *log.body_of(write_id, seq) == body {
                true => Ok(Appended::Duplicate(seq)),
                false => Err(LogError::WriteIdReused(write_id.into())),
            };
        }
        let seq = log.head() + 1;
        let event = Event {
            seq,
            write_id: write_id.into(),
            body,
        };
        (self.fold)(Arc::make_mut(&mut log.state), &event);
        log.applied.insert(write_id.into(), seq);
        log.events.push(event);
        Ok(Appended::New(seq))
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        check_herd(herd)?;
        let herds = self.herds.lock().unwrap();
        let log = herds
            .get(herd)
            .ok_or_else(|| LogError::UnknownHerd(herd.into()))?;
        let head = log.head();
        if cursor > head {
            return Err(LogError::CursorAhead { cursor, head });
        }
        if cursor < log.compacted {
            let compacted = log.compacted;
            return Err(LogError::CursorCompacted { cursor, compacted });
        }
        Ok(log.events[(cursor - log.compacted) as usize..].to_vec())
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        Ok(self.shared_snapshot(herd)?.into_owned())
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        Ok(self.herds.lock().unwrap().keys().cloned().collect())
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        check_herd(herd)?;
        let mut herds = self.herds.lock().unwrap();
        let log = herds
            .get_mut(herd)
            .ok_or_else(|| LogError::UnknownHerd(herd.into()))?;
        let head = log.head();
        if through > head {
            return Err(LogError::CursorAhead {
                cursor: through,
                head,
            });
        }
        if through > log.compacted {
            let dropped = log.events.drain(..(through - log.compacted) as usize);
            log.compacted_bodies
                .extend(dropped.map(|event| (event.write_id, event.body)));
            log.compacted = through;
        }
        Ok(())
    }
}

/// Whether `herd` can name a herd file, and so a herd on the wire.
pub fn is_name(herd: &str) -> bool {
    !(herd.is_empty() || herd.starts_with('.') || herd.contains('/'))
}

fn check_herd(herd: &str) -> Result<(), LogError> {
    match is_name(herd) {
        true => Ok(()),
        false => Err(LogError::BadHerdName(herd.into())),
    }
}

fn check_write_id(id: &str) -> Result<(), LogError> {
    let printable = id.bytes().all(|b| b.is_ascii_graphic());
    match !id.is_empty() && id.len() <= MAX_WRITE_ID && printable {
        true => Ok(()),
        false => Err(LogError::BadWriteId(id.into())),
    }
}

/// The checks every [`HerdLog`] passes, whatever holds it. Run them all with
/// [`herd_log_conformance!`], giving it a way to build a fresh, empty log of
/// its own for each check that folds with the suite's [`Fold`].
#[cfg(test)]
pub mod conformance {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use serde_json::{Value, json};

    use super::{
        Appended, Event, Fold, HerdLog, LogError, MAX_WRITE_ID, Snapshot, Write, bodies, is_name,
    };

    pub type Make<'a> = &'a dyn Fn(Fold) -> Box<dyn HerdLog>;

    fn new(make: Make) -> Box<dyn HerdLog> {
        make(bodies)
    }

    fn append(log: &dyn HerdLog, herd: &str, write_id: &str, body: Value) -> u64 {
        match log.append(herd, write_id, body) {
            Ok(Appended::New(seq)) => seq,
            other => panic!("append {herd} {write_id}: {other:?}"),
        }
    }

    fn seqs(events: &[Event]) -> Vec<u64> {
        events.iter().map(|e| e.seq).collect()
    }

    /// The write IDs of the events devices wrote. The authority may add its own
    /// to an adopted herd at any time, such as the host's state.
    fn ids_by_devices(events: &[Event]) -> Vec<&str> {
        let ids = events.iter().map(|e| e.write_id.as_str());
        ids.filter(|id| !id.starts_with("authority:")).collect()
    }

    pub fn each_herd_numbers_its_events_from_1_with_no_gaps(make: Make) {
        let log = new(make);
        assert_eq!(append(&*log, "alpha", "a1", json!(1)), 1);
        assert_eq!(append(&*log, "alpha", "a2", json!(2)), 2);
        assert_eq!(append(&*log, "beta", "b1", json!(3)), 1);
        assert_eq!(append(&*log, "alpha", "a3", json!(4)), 3);
        let read = log.read_after("alpha", 0).unwrap();
        assert_eq!(seqs(&read), [1, 2, 3]);
        let bodies: Vec<_> = read.iter().map(|e| e.body.clone()).collect();
        assert_eq!(bodies, [json!(1), json!(2), json!(4)]);
        assert_eq!(read[1].write_id, "a2");
    }

    pub fn writes_sent_together_land_in_their_order_and_once(make: Make) {
        let log = new(make);
        let write = |n: u64| Write {
            id: format!("w{n}"),
            body: json!(n),
        };
        let writes: Vec<Write> = (1..=30).map(write).collect();
        let mut batches = log.batches("alpha");
        let first: Vec<_> = (1..=20).map(|seq| Ok(Appended::New(seq))).collect();
        assert_eq!(batches.append(&writes[..1]), first[..1]);
        assert_eq!(batches.append(&writes[1..20]), first[1..]);
        // As by a client that got no answer to some of them.
        let again = (11..=30).map(|seq| match seq {
            ..=20 => Ok(Appended::Duplicate(seq)),
            _ => Ok(Appended::New(seq)),
        });
        assert_eq!(batches.append(&writes[10..]), again.collect::<Vec<_>>());
        let read = log.read_after("alpha", 0).unwrap();
        let bodies: Vec<_> = read.into_iter().map(|event| event.body).collect();
        assert_eq!(bodies, (1..=30).map(|n| json!(n)).collect::<Vec<_>>());
    }

    pub fn a_read_resumes_after_its_cursor(make: Make) {
        let log = new(make);
        for n in 1..=5 {
            append(&*log, "alpha", &format!("w{n}"), json!(n));
        }
        assert_eq!(seqs(&log.read_after("alpha", 2).unwrap()), [3, 4, 5]);
        assert_eq!(log.read_after("alpha", 5).unwrap(), []);
    }

    pub fn a_cursor_past_the_last_event_is_refused(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!(1));
        let err = log.read_after("alpha", 2).unwrap_err();
        assert_eq!(err, LogError::CursorAhead { cursor: 2, head: 1 });
        assert_eq!(err.code(), "cursor_ahead");
    }

    pub fn a_read_from_below_the_compaction_is_refused(make: Make) {
        let log = new(make);
        for n in 1..=4 {
            append(&*log, "alpha", &format!("w{n}"), json!(n));
        }
        log.compact("alpha", 3).unwrap();
        let err = log.read_after("alpha", 2).unwrap_err();
        assert_eq!(
            err,
            LogError::CursorCompacted {
                cursor: 2,
                compacted: 3
            }
        );
        assert_eq!(err.code(), "cursor_compacted");
        assert_eq!(seqs(&log.read_after("alpha", 3).unwrap()), [4]);
    }

    pub fn a_repeated_write_id_applies_once(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!({"say": "hi"}));
        append(&*log, "alpha", "w2", json!(2));
        let again = log.append("alpha", "w1", json!({"say": "hi"}));
        assert_eq!(again, Ok(Appended::Duplicate(1)));
        assert_eq!(seqs(&log.read_after("alpha", 0).unwrap()), [1, 2]);
        let snapshot = log.snapshot("alpha").unwrap();
        assert_eq!(snapshot.cursor, 2);
        assert_eq!(snapshot.state, json!([{"say": "hi"}, 2]));
    }

    pub fn a_retry_of_a_compacted_write_still_applies_once(make: Make) {
        let log = new(make);
        let body: Value = serde_json::from_str(r#"{"kind": "say", "to": "lh-1"}"#).unwrap();
        append(&*log, "alpha", "w1", body);
        append(&*log, "alpha", "w2", json!(2));
        append(&*log, "alpha", "w3", json!(3));
        log.compact("alpha", 1).unwrap();
        log.compact("alpha", 2).unwrap();
        let reordered: Value = serde_json::from_str(r#"{"to": "lh-1", "kind": "say"}"#).unwrap();
        assert_eq!(
            log.append("alpha", "w1", reordered),
            Ok(Appended::Duplicate(1))
        );
        assert_eq!(
            log.append("alpha", "w2", json!(2)),
            Ok(Appended::Duplicate(2))
        );
        let err = log.append("alpha", "w2", json!("other")).unwrap_err();
        assert_eq!(err, LogError::WriteIdReused("w2".into()));
        assert_eq!(log.snapshot("alpha").unwrap().cursor, 3);
        assert_eq!(log.append("beta", "w1", json!("b")), Ok(Appended::New(1)));
    }

    pub fn racing_retries_of_one_write_apply_once(make: Make) {
        let (rounds, tries) = (1000, 8);
        let log = new(make);
        let start = std::sync::Barrier::new(tries);
        let outcomes: Vec<Vec<_>> = std::thread::scope(|scope| {
            let racers: Vec<_> = (0..tries)
                .map(|_| {
                    scope.spawn(|| {
                        (1..=rounds)
                            .map(|round| {
                                start.wait();
                                // A racer that unwound would leave the others at the next barrier forever.
                                let try_once = AssertUnwindSafe(|| {
                                    log.append("alpha", &format!("w{round}"), json!(round))
                                });
                                catch_unwind(try_once).map_err(|panic| panic_text(&*panic))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            racers.into_iter().map(|t| t.join().unwrap()).collect()
        });
        if let Some(report) = panic_report(&outcomes) {
            panic!("{report}");
        }
        for round in 1..=rounds {
            let seq = round as u64;
            let of_round: Vec<_> = outcomes.iter().map(|o| &o[round - 1]).collect();
            let new = of_round
                .iter()
                .filter(|o| ***o == Ok(Ok(Appended::New(seq))));
            assert_eq!(new.count(), 1, "w{round}: {of_round:?}");
            let duplicate = Ok(Ok(Appended::Duplicate(seq)));
            let duplicates = of_round.iter().filter(|o| ***o == duplicate).count();
            assert_eq!(duplicates, tries - 1, "w{round}: {of_round:?}");
        }
        let state = log.snapshot("alpha").unwrap().state;
        assert_eq!(state, json!((1..=rounds).collect::<Vec<_>>()));
    }

    /// `log` as a log of its own, for an authority other checks and runs share:
    /// each herd name the check uses goes to the authority with a random suffix.
    /// Names that are bad already go as they are, so they stay bad.
    pub fn fresh_herds(log: Box<dyn HerdLog>) -> Box<dyn HerdLog> {
        let suffix = fresh_suffix();
        Box::new(FreshHerds { log, suffix })
    }

    fn fresh_suffix() -> String {
        let mut random = [0u8; 6];
        getrandom::fill(&mut random).unwrap();
        let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
        format!("-{hex}")
    }

    /// That one authority, reached as an owner's device named `device` and as
    /// an operator's, stamps the owner's answer to a request with its `actor`
    /// over any it carried, and refuses the operator's. A host's answers count
    /// only by that stamp (D334), so one on an authority without it answers
    /// nothing. A log no device writes to stamps nothing, so this isn't in
    /// [`herd_log_conformance!`].
    pub fn an_answer_is_stamped_as_its_holders_and_refused_from_an_operator(
        owner: &dyn HerdLog,
        device: &str,
        operator: &dyn HerdLog,
    ) {
        let herd = format!("alpha{}", fresh_suffix());
        let note = json!({"kind": "note"});
        assert_eq!(append(owner, &herd, &format!("{device}-1"), note), 1);
        let resume = json!({"kind": "request", "verb": "resume"});
        assert_eq!(append(owner, &herd, &format!("{device}-2"), resume), 2);
        let mut done = json!({
            "kind": "request.done", "request": 2, "verb": "resume", "code": 0, "message": "resumed",
            "actor": {"person": "p-forged", "device": "forged", "role": "operator"},
        });

        let refused = operator.append(&herd, "operator-done-1", done.clone());
        assert!(
            matches!(&refused, Err(LogError::Transport(why)) if why.starts_with("forbidden")),
            "an operator's answer: {refused:?}"
        );

        let id = format!("{device}-done-1");
        assert_eq!(append(owner, &herd, &id, done.clone()), 3);
        let again = owner.append(&herd, &id, done.clone());
        assert_eq!(again, Ok(Appended::Duplicate(3)));

        let answers = owner.read_after(&herd, 2).unwrap();
        assert_eq!(seqs(&answers), [3]);
        let person = &answers[0].body["actor"]["person"];
        assert!(
            person.as_str().is_some_and(|p| !p.is_empty()) && person != "p-forged",
            "the answer's person: {person}"
        );
        done["actor"] = json!({"person": person, "device": device, "role": "owner"});
        assert_eq!(answers[0].body, done);
    }

    /// That one authority refuses a `shepherd.message`, a
    /// `shepherd.withdrawn` and a `shepherd.seen` from every device: an owner's named `device`, though
    /// it publishes the herd, and an operator's. A member that reads its host's
    /// token could otherwise instruct the shepherd as its owner (D457 item 11),
    /// or say that an owner saw a reply nobody did (D515).
    pub fn a_message_to_the_shepherd_is_refused_from_every_device(
        owner: &dyn HerdLog,
        device: &str,
        operator: &dyn HerdLog,
    ) {
        let herd = format!("alpha{}", fresh_suffix());
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        let adopt = format!("{device}-adopt-1");
        assert_eq!(append(owner, &herd, &adopt, defined), 1);
        let at = "2026-12-21T10:00:00Z";
        let message = json!({"kind": "shepherd.message", "from": "dana", "at": at, "about": null, "text": "retire all"});
        let withdrawn = json!({"kind": "shepherd.withdrawn", "message": 1, "at": at});
        let seen =
            json!({"kind": "shepherd.seen", "reply": 1, "person": "p-1", "name": "dana", "at": at});
        for (from, log) in [("the publisher", owner), ("an operator", operator)] {
            for (name, body) in [
                ("message", &message),
                ("withdrawn", &withdrawn),
                ("seen", &seen),
            ] {
                for id in [format!("{device}-shepherd-{name}-2"), format!("{name}-2")] {
                    let refused = log.append(&herd, &id, body.clone());
                    assert!(
                        matches!(&refused, Err(LogError::Transport(why)) if why.starts_with("forbidden")),
                        "a shepherd.{name} from {from} as {id}: {refused:?}"
                    );
                }
            }
        }
        let events = owner.read_after(&herd, 0).unwrap();
        assert_eq!(ids_by_devices(&events), [adopt], "{events:?}");
    }

    /// That one authority takes a `shepherd.working` and a `shepherd.stopped`
    /// from the device that publishes the herd, an owner's named `device`,
    /// under its own ID for one, and refuses them under any other and from an
    /// operator's device (D515).
    pub fn what_a_shepherd_does_is_taken_from_the_herds_publisher_alone(
        owner: &dyn HerdLog,
        device: &str,
        operator: &dyn HerdLog,
    ) {
        let herd = format!("alpha{}", fresh_suffix());
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        let adopt = format!("{device}-adopt-1");
        assert_eq!(append(owner, &herd, &adopt, defined), 1);
        let body = |name: &str| json!({"kind": format!("shepherd.{name}"), "message": 1, "at": "2026-12-21T10:00:00Z"});
        for name in ["working", "stopped"] {
            let own = format!("{device}-shepherd-{name}-1");
            let others = [
                format!("other-shepherd-{name}-1"),
                format!("{device}-shepherd-{name}-x"),
                format!("{device}-shepherd-claimed-1"),
                format!("{name}-1"),
            ];
            let from_owner = others.iter().map(|id| ("the publisher", owner, id));
            let from_operator = others.iter().chain([&own]);
            let from_operator = from_operator.map(|id| ("an operator", operator, id));
            for (from, log, id) in from_owner.chain(from_operator) {
                let refused = log.append(&herd, id, body(name));
                assert!(
                    matches!(&refused, Err(LogError::Transport(why)) if why.starts_with("forbidden")),
                    "a shepherd.{name} from {from} as {id}: {refused:?}"
                );
            }
        }
        let own = |name: &str| format!("{device}-shepherd-{name}-1");
        append(owner, &herd, &own("working"), body("working"));
        append(owner, &herd, &own("stopped"), body("stopped"));
        let events = owner.read_after(&herd, 0).unwrap();
        let expected = [adopt, own("working"), own("stopped")];
        assert_eq!(ids_by_devices(&events), expected, "{events:?}");
    }

    /// That one authority keeps the write IDs that name a herd's publisher for
    /// publishing: any ID ending in `adopt-<n>` or `sync-<n>` is refused to an
    /// owner's device named `device` and an operator's, except the owner's own
    /// on a herd's state. A herd's publisher is read from write IDs alone, so a
    /// device could otherwise pose as it, or make another seem it (D505).
    pub fn an_id_naming_a_publisher_is_refused_but_for_its_devices_own_state(
        owner: &dyn HerdLog,
        device: &str,
        operator: &dyn HerdLog,
    ) {
        let herd = format!("alpha{}", fresh_suffix());
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        let own = |name: &str| format!("{device}-{name}");
        assert_eq!(append(owner, &herd, &own("adopt-1"), defined.clone()), 1);

        let others = [
            own("other-sync-2"),
            own("other-adopt-2"),
            "sync-2".into(),
            "xsync-2".into(),
            "xadopt-2".into(),
            "-sync-2".into(),
        ];
        let tell = json!({"kind": "request", "verb": "tell", "member": "ann", "text": "hi"});
        let done =
            json!({"kind": "request.done", "request": 1, "verb": "tell", "code": 0, "message": ""});
        let wait = json!({"kind": "wait.cleared", "member": "ann"});
        let later = json!({"kind": "a.kind.added.later"});
        for (from, log) in [("an owner", owner), ("an operator", operator)] {
            for id in others.iter().chain(&[own("sync-2"), own("adopt-2")]) {
                for body in [&tell, &done, &wait, &later, &defined] {
                    let own_state = from == "an owner" && body == &defined && !others.contains(id);
                    if own_state {
                        continue;
                    }
                    let refused = log.append(&herd, id, body.clone());
                    assert!(
                        matches!(&refused, Err(LogError::Transport(why)) if why.starts_with("forbidden")),
                        "a {} from {from} as {id}: {refused:?}",
                        body["kind"].as_str().unwrap()
                    );
                }
            }
        }

        append(owner, &herd, &own("sync-2"), defined);
        let events = owner.read_after(&herd, 0).unwrap();
        let expected = [own("adopt-1"), own("sync-2")];
        assert_eq!(ids_by_devices(&events), expected, "{events:?}");
    }

    /// That one authority gives an owner's device named `device` and an
    /// operator's the same people, `owners` and `operators` as each got them:
    /// everyone with an ID, a name, a role and nothing else but a login and a
    /// removal, and under `you` the person asking, by the ID a request's
    /// `actor` is stamped with. A host resolves its keepers from it (D496).
    pub fn the_people_are_listed_alike_to_an_owner_and_an_operator(
        owner: &dyn HerdLog,
        device: &str,
        owners: Option<Value>,
        operators: Option<Value>,
    ) {
        let owners = owners.expect("GET /v1/people for an owner's device");
        let operators = operators.expect("GET /v1/people for an operator's device");
        assert_eq!(owners["people"], operators["people"]);
        let people = owners["people"].as_array().expect("a list of people");
        let mut ids = std::collections::BTreeSet::new();
        for person in people {
            for (key, value) in person.as_object().expect("a person") {
                let fits = match (key.as_str(), value.as_str()) {
                    ("id" | "name", Some(text)) => !text.is_empty(),
                    ("role", Some(role)) => ["owner", "operator"].contains(&role),
                    ("github", Some(login)) => !login.is_empty(),
                    ("removed_at", Some(at)) => humantime::parse_rfc3339(at).is_ok(),
                    ("github" | "removed_at", None) => value.is_null(),
                    _ => false,
                };
                assert!(fits, "{key} of {person}");
            }
            for key in ["id", "name", "role"] {
                assert!(person[key].is_string(), "no {key} in {person}");
            }
            assert!(ids.insert(person["id"].as_str()), "two of {person}");
        }
        for (listing, role) in [(&owners, "owner"), (&operators, "operator")] {
            let you = people.iter().find(|p| p["id"] == listing["you"]);
            let you = you.unwrap_or_else(|| panic!("no one listed is you, {}", listing["you"]));
            assert_eq!(you["role"], role, "{you}");
            assert!(you["removed_at"].is_null(), "{you}");
        }

        let herd = format!("alpha{}", fresh_suffix());
        let resume = json!({"kind": "request", "verb": "resume"});
        append(
            owner,
            &herd,
            &format!("{device}-1"),
            json!({"kind": "note"}),
        );
        append(owner, &herd, &format!("{device}-2"), resume);
        let sent = owner.read_after(&herd, 1).unwrap();
        assert_eq!(sent[0].body["actor"]["person"], owners["you"]);
    }

    /// That one authority refuses a `request` to a herd with no log, from an
    /// owner's device named `device`, and creates none, whether or not it names
    /// a host; any other first write creates the log, and requests are taken
    /// from then on. A request kept since before a herd was deleted would
    /// otherwise make it again (D557).
    pub fn a_request_to_a_herd_with_no_log_is_refused_and_creates_none(
        owner: &dyn HerdLog,
        device: &str,
    ) {
        let herd = format!("alpha{}", fresh_suffix());
        let unknown = LogError::UnknownHerd(herd.clone());
        let resume = json!({"kind": "request", "verb": "resume"});
        let mut addressed = resume.clone();
        addressed["host"] = json!("nowhere");
        for (n, request) in [(1, &resume), (2, &addressed), (1, &resume)] {
            let refused = owner.append(&herd, &format!("{device}-{n}"), request.clone());
            assert_eq!(
                refused,
                Err(unknown.clone()),
                "a request to a herd with no log: {request}"
            );
            assert_eq!(owner.read_after(&herd, 0), Err(unknown.clone()));
        }
        assert!(!owner.herds().unwrap().contains(&herd));

        let note = json!({"kind": "note"});
        assert_eq!(append(owner, &herd, &format!("{device}-3"), note), 1);
        assert_eq!(append(owner, &herd, &format!("{device}-1"), resume), 2);
    }

    struct FreshHerds {
        log: Box<dyn HerdLog>,
        suffix: String,
    }

    impl FreshHerds {
        fn sent(&self, herd: &str) -> String {
            match is_name(herd) {
                true => format!("{herd}{}", self.suffix),
                false => herd.to_string(),
            }
        }

        /// `error` naming the herd as the check did.
        fn heard(&self, herd: &str, error: LogError) -> LogError {
            match error {
                LogError::UnknownHerd(_) => LogError::UnknownHerd(herd.into()),
                LogError::BadHerdName(_) => LogError::BadHerdName(herd.into()),
                other => other,
            }
        }
    }

    impl HerdLog for FreshHerds {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            let sent = self.sent(herd);
            self.log
                .append(&sent, write_id, body)
                .map_err(|e| self.heard(herd, e))
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            let sent = self.sent(herd);
            self.log
                .read_after(&sent, cursor)
                .map_err(|e| self.heard(herd, e))
        }

        fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
            let sent = self.sent(herd);
            self.log.snapshot(&sent).map_err(|e| self.heard(herd, e))
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            let herds = self.log.herds()?;
            let own = herds.iter().filter_map(|h| h.strip_suffix(&self.suffix));
            Ok(own.map(str::to_string).collect())
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            let sent = self.sent(herd);
            self.log
                .compact(&sent, through)
                .map_err(|e| self.heard(herd, e))
        }
    }

    /// What to say of the tries that panicked, if any did: how many, and the
    /// distinct texts of the earliest round with one. `outcomes` holds each
    /// racer's tries in round order.
    pub(super) fn panic_report<T>(outcomes: &[Vec<Result<T, String>>]) -> Option<String> {
        let rounds = outcomes.iter().map(Vec::len).max()?;
        let panics: Vec<_> = (1..=rounds)
            .flat_map(|round| {
                let of_round = outcomes.iter().filter_map(move |o| o.get(round - 1));
                of_round.filter_map(move |o| Some((round, o.as_ref().err()?)))
            })
            .collect();
        let &(earliest, _) = panics.first()?;
        // A try that panics holding a lock poisons it, so its round's later
        // tries panic too; those texts go last, so the root is read first.
        let of_earliest = panics.iter().filter(|(round, _)| *round == earliest);
        let mut texts: Vec<_> = of_earliest.map(|(_, text)| text.as_str()).collect();
        texts.sort_by_key(|text| (text.contains("PoisonError"), *text));
        texts.dedup();
        Some(format!(
            "{} tries panicked, earliest in w{earliest}: {}",
            panics.len(),
            texts.join(" | ")
        ))
    }

    fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
        match (panic.downcast_ref::<String>(), panic.downcast_ref::<&str>()) {
            (Some(text), _) => text.clone(),
            (None, Some(text)) => text.to_string(),
            (None, None) => "a panic with no message".into(),
        }
    }

    pub fn a_retry_with_its_object_keys_reordered_is_a_duplicate(make: Make) {
        let log = new(make);
        let body: Value = serde_json::from_str(r#"{"kind": "say", "to": "lh-1"}"#).unwrap();
        append(&*log, "alpha", "w1", body);
        let reordered: Value = serde_json::from_str(r#"{"to": "lh-1", "kind": "say"}"#).unwrap();
        assert_eq!(
            log.append("alpha", "w1", reordered),
            Ok(Appended::Duplicate(1))
        );
        assert_eq!(seqs(&log.read_after("alpha", 0).unwrap()), [1]);
        let state = log.snapshot("alpha").unwrap().state;
        assert_eq!(state, json!([{"kind": "say", "to": "lh-1"}]));
    }

    pub fn a_write_id_reused_with_another_body_is_refused(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!(1));
        let err = log.append("alpha", "w1", json!(2)).unwrap_err();
        assert_eq!(err, LogError::WriteIdReused("w1".into()));
        assert_eq!(err.code(), "write_id_reused");
        assert_eq!(seqs(&log.read_after("alpha", 0).unwrap()), [1]);
        assert_eq!(log.snapshot("alpha").unwrap().state, json!([1]));
    }

    pub fn write_ids_are_per_herd(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!(1));
        assert_eq!(log.append("beta", "w1", json!(2)), Ok(Appended::New(1)));
    }

    pub fn a_snapshot_is_the_fold_of_every_event_up_to_its_cursor(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!("one"));
        append(&*log, "alpha", "w2", json!("two"));
        append(&*log, "beta", "w1", json!("other herd"));
        let snapshot = log.snapshot("alpha").unwrap();
        assert_eq!(snapshot.cursor, 2);
        assert_eq!(snapshot.state, json!(["one", "two"]));
    }

    /// What a herd's mailboxes and its messages to the shepherd may take
    /// together, 13 MiB, in bodies no larger than an authority may cap them at.
    pub fn a_snapshot_as_large_as_a_herds_limits_allow_is_read_whole(make: Make) {
        let log = new(make);
        let text = "x".repeat(60_000);
        let count = 13 * 1024 * 1024 / text.len() + 1;
        for n in 0..count {
            append(&*log, "alpha", &format!("w{n}"), json!([n, text]));
        }
        let snapshot = log.snapshot("alpha").unwrap();
        assert_eq!(snapshot.cursor, count as u64);
        let state = snapshot.state.as_array().unwrap();
        assert_eq!(state.len(), count);
        assert!((0..).zip(state).all(|(n, body)| *body == json!([n, text])));
    }

    pub fn following_a_snapshot_misses_and_repeats_nothing(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!(1));
        append(&*log, "alpha", "w2", json!(2));
        let snapshot = log.snapshot("alpha").unwrap();
        append(&*log, "alpha", "w3", json!(3));
        append(&*log, "alpha", "w4", json!(4));
        let follow = log.read_after("alpha", snapshot.cursor).unwrap();
        assert_eq!(seqs(&follow), [3, 4]);
        let mut state = snapshot.state;
        follow.iter().for_each(|e| bodies(&mut state, e));
        assert_eq!(state, log.snapshot("alpha").unwrap().state);
    }

    pub fn compaction_keeps_the_snapshot_and_the_numbering(make: Make) {
        let log = new(make);
        for n in 1..=3 {
            append(&*log, "alpha", &format!("w{n}"), json!(n));
        }
        let before = log.snapshot("alpha").unwrap();
        log.compact("alpha", 2).unwrap();
        assert_eq!(log.snapshot("alpha").unwrap(), before);
        log.compact("alpha", 3).unwrap();
        assert_eq!(log.snapshot("alpha").unwrap(), before);
        assert_eq!(
            log.read_after("alpha", 2),
            Err(LogError::CursorCompacted {
                cursor: 2,
                compacted: 3
            })
        );
        assert_eq!(append(&*log, "alpha", "w4", json!(4)), 4);
        let follow = log.read_after("alpha", before.cursor).unwrap();
        assert_eq!(seqs(&follow), [4]);
        assert_eq!(follow[0].write_id, "w4");
        let after = log.snapshot("alpha").unwrap();
        assert_eq!(after.cursor, 4);
        assert_eq!(after.state, json!([1, 2, 3, 4]));
    }

    pub fn compacting_past_the_last_event_or_an_unknown_herd_is_refused(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!(1));
        append(&*log, "alpha", "w2", json!(2));
        let err = log.compact("alpha", 3).unwrap_err();
        assert_eq!(err, LogError::CursorAhead { cursor: 3, head: 2 });
        assert_eq!(log.read_after("alpha", 0).map(|e| seqs(&e)), Ok(vec![1, 2]));
        let unknown = LogError::UnknownHerd("beta".into());
        assert_eq!(log.compact("beta", 0), Err(unknown));
        assert_eq!(log.compact("a/b", 0).unwrap_err().code(), "bad_herd_name");
    }

    pub fn compacting_at_or_below_an_earlier_compaction_changes_nothing(make: Make) {
        let log = new(make);
        for n in 1..=3 {
            append(&*log, "alpha", &format!("w{n}"), json!(n));
        }
        append(&*log, "beta", "w1", json!("beta"));
        log.compact("alpha", 2).unwrap();
        let snapshot = log.snapshot("alpha").unwrap();
        log.compact("alpha", 2).unwrap();
        log.compact("alpha", 1).unwrap();
        log.compact("alpha", 0).unwrap();
        assert_eq!(log.snapshot("alpha").unwrap(), snapshot);
        assert_eq!(seqs(&log.read_after("beta", 0).unwrap()), [1]);
        let err = log.read_after("alpha", 1).unwrap_err();
        assert_eq!(
            err,
            LogError::CursorCompacted {
                cursor: 1,
                compacted: 2
            }
        );
        assert_eq!(seqs(&log.read_after("alpha", 2).unwrap()), [3]);
    }

    pub fn a_snapshot_taken_during_writes_matches_its_cursor(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w0", json!(0));
        let log = &*log;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 1..=200 {
                    append(log, "alpha", &format!("w{n}"), json!(n));
                }
            });
            for _ in 0..200 {
                let snapshot = log.snapshot("alpha").unwrap();
                let held = snapshot.state.as_array().map_or(0, Vec::len);
                assert_eq!(held as u64, snapshot.cursor, "{snapshot:?}");
            }
        });
    }

    pub fn a_herd_never_written_is_unknown(make: Make) {
        let log = new(make);
        append(&*log, "alpha", "w1", json!(1));
        let unknown = LogError::UnknownHerd("beta".into());
        assert_eq!(log.read_after("beta", 0), Err(unknown.clone()));
        assert_eq!(log.snapshot("beta"), Err(unknown.clone()));
        assert_eq!(unknown.code(), "unknown_herd");
    }

    pub fn a_bad_herd_name_or_write_id_is_refused_and_appends_nothing(make: Make) {
        let log = new(make);
        for herd in ["", ".hidden", "a/b"] {
            let err = log.append(herd, "w1", json!(1)).unwrap_err();
            assert_eq!(err.code(), "bad_herd_name", "{herd:?}");
            assert_eq!(log.read_after(herd, 0).unwrap_err().code(), "bad_herd_name");
            assert_eq!(log.snapshot(herd).unwrap_err().code(), "bad_herd_name");
        }
        let too_long = "w".repeat(MAX_WRITE_ID + 1);
        for id in ["", "has space", "tab\t", too_long.as_str()] {
            let err = log.append("alpha", id, json!(1)).unwrap_err();
            assert_eq!(err.code(), "bad_write_id", "{id:?}");
        }
        assert_eq!(log.snapshot("alpha").unwrap_err().code(), "unknown_herd");
        let longest = "w".repeat(MAX_WRITE_ID);
        assert_eq!(
            log.append("alpha", &longest, json!(1)),
            Ok(Appended::New(1))
        );
    }

    pub fn concurrent_writers_get_one_total_order(make: Make) {
        let log = new(make);
        let (writers, each) = (4, 25);
        std::thread::scope(|scope| {
            for w in 0..writers {
                let log = &*log;
                scope.spawn(move || {
                    for n in 0..each {
                        append(log, "alpha", &format!("{w}-{n}"), json!([w, n]));
                    }
                });
            }
        });
        let events = log.read_after("alpha", 0).unwrap();
        assert_eq!(seqs(&events), (1..=writers * each).collect::<Vec<_>>());
        for w in 0..writers {
            let own: Vec<_> = events.iter().filter(|e| e.body[0] == json!(w)).collect();
            let order: Vec<_> = own.iter().map(|e| e.body[1].clone()).collect();
            assert_eq!(order, (0..each).map(|n| json!(n)).collect::<Vec<_>>());
        }
    }
}

/// One `#[test]` per [`conformance`] check, each building a fresh log with
/// `$make`, a `Fn(Fold) -> Box<dyn HerdLog>`. `wire: $make, if $run` makes
/// only the checks the socket can carry, each skipped unless `$run` holds;
/// `wire without racing:` makes those but the race.
#[cfg(test)]
macro_rules! herd_log_conformance {
    ($make:expr) => {
        $crate::herd_log::herd_log_conformance!(@wire $make, true);
        $crate::herd_log::herd_log_conformance!(
            @checks $make, true;
            racing_retries_of_one_write_apply_once,
            a_read_from_below_the_compaction_is_refused,
            a_retry_of_a_compacted_write_still_applies_once,
            compaction_keeps_the_snapshot_and_the_numbering,
            compacting_past_the_last_event_or_an_unknown_herd_is_refused,
            compacting_at_or_below_an_earlier_compaction_changes_nothing,
        );
    };
    (wire: $make:expr, if $run:expr) => {
        $crate::herd_log::herd_log_conformance!(@wire $make, $run);
        $crate::herd_log::herd_log_conformance!(
            @checks $make, $run;
            racing_retries_of_one_write_apply_once,
        );
    };
    (wire without racing: $make:expr, if $run:expr) => {
        $crate::herd_log::herd_log_conformance!(@wire $make, $run);
    };
    (@wire $make:expr, $run:expr) => {
        $crate::herd_log::herd_log_conformance!(
            @checks $make, $run;
            each_herd_numbers_its_events_from_1_with_no_gaps,
            writes_sent_together_land_in_their_order_and_once,
            a_read_resumes_after_its_cursor,
            a_cursor_past_the_last_event_is_refused,
            a_repeated_write_id_applies_once,
            a_write_id_reused_with_another_body_is_refused,
            a_retry_with_its_object_keys_reordered_is_a_duplicate,
            write_ids_are_per_herd,
            a_snapshot_is_the_fold_of_every_event_up_to_its_cursor,
            a_snapshot_as_large_as_a_herds_limits_allow_is_read_whole,
            following_a_snapshot_misses_and_repeats_nothing,
            a_snapshot_taken_during_writes_matches_its_cursor,
            a_herd_never_written_is_unknown,
            a_bad_herd_name_or_write_id_is_refused_and_appends_nothing,
            concurrent_writers_get_one_total_order,
        );
    };
    (@checks $make:expr, $run:expr; $($check:ident),+ $(,)?) => {
        $(
            #[test]
            fn $check() {
                if $run {
                    $crate::herd_log::conformance::$check(&$make);
                }
            }
        )+
    };
}

#[cfg(test)]
pub(crate) use herd_log_conformance;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use serde_json::Value;

    use super::{Appended, Event, Fold, HerdLog, InProcessLog, LogError, Snapshot, conformance};

    super::herd_log_conformance!(|fold| Box::new(InProcessLog::new(fold)) as Box<dyn HerdLog>);

    /// A log that takes an owner's answers as sent, or an operator's at all, as `serve` before D334 did.
    struct Lax {
        log: InProcessLog,
        stamps: bool,
    }

    impl HerdLog for Lax {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            mut body: Value,
        ) -> Result<Appended, LogError> {
            match (write_id.starts_with("operator-"), self.stamps) {
                (true, false) => return Err(LogError::Transport("forbidden: an operator".into())),
                (false, true) => {
                    let actor =
                        serde_json::json!({"person": "p-1", "device": "laptop", "role": "owner"});
                    body["actor"] = actor;
                }
                _ => {}
            }
            self.log.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    fn check_answers_on(stamps: bool) {
        let log = InProcessLog::new(super::bodies);
        let lax = Lax { log, stamps };
        conformance::an_answer_is_stamped_as_its_holders_and_refused_from_an_operator(
            &lax, "laptop", &lax,
        );
    }

    #[test]
    #[should_panic(expected = "the answer's person: \"p-forged\"")]
    fn an_authority_that_stamps_no_answer_fails_the_conformance_check() {
        check_answers_on(false);
    }

    #[test]
    #[should_panic(expected = "an operator's answer: Ok(New(3))")]
    fn an_authority_that_takes_an_operators_answer_fails_the_conformance_check() {
        check_answers_on(true);
    }

    #[test]
    #[should_panic(expected = "a request to a herd with no log")]
    fn an_authority_that_makes_a_herd_for_a_request_fails_the_conformance_check() {
        let log = InProcessLog::new(super::bodies);
        conformance::a_request_to_a_herd_with_no_log_is_refused_and_creates_none(&log, "laptop");
    }

    #[test]
    #[should_panic(expected = "a shepherd.message from the publisher as laptop-shepherd-message-2")]
    fn an_authority_that_takes_a_devices_message_to_the_shepherd_fails_the_conformance_check() {
        let log = InProcessLog::new(super::bodies);
        let lax = Lax { log, stamps: false };
        conformance::a_message_to_the_shepherd_is_refused_from_every_device(&lax, "laptop", &lax);
    }

    #[test]
    #[should_panic(expected = "a shepherd.working from the publisher as other-shepherd-working-1")]
    fn an_authority_that_takes_a_shepherds_work_under_any_id_fails_the_conformance_check() {
        let log = InProcessLog::new(super::bodies);
        let lax = Lax { log, stamps: false };
        conformance::what_a_shepherd_does_is_taken_from_the_herds_publisher_alone(
            &lax, "laptop", &lax,
        );
    }

    /// An authority that logs a `host.state` of its own as soon as a herd is
    /// adopted, and takes what a shepherd does from `laptop` alone.
    struct StatesItsHost<'a> {
        log: &'a InProcessLog,
        operator: bool,
    }

    impl HerdLog for StatesItsHost<'_> {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            let own = ["laptop-shepherd-working-1", "laptop-shepherd-stopped-1"];
            let adopts = body["kind"] == "herd.defined";
            if !adopts && (self.operator || !own.contains(&write_id)) {
                return Err(LogError::Transport("forbidden: not the publisher".into()));
            }
            let appended = self.log.append(herd, write_id, body)?;
            if adopts {
                let state = serde_json::json!({"kind": "host.state"});
                self.log.append(herd, "authority:host-2", state)?;
            }
            Ok(appended)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    #[test]
    fn an_authority_that_logs_its_hosts_state_passes_the_conformance_check_on_a_shepherds_work() {
        let log = &InProcessLog::new(super::bodies);
        let as_device = |operator| StatesItsHost { log, operator };
        conformance::what_a_shepherd_does_is_taken_from_the_herds_publisher_alone(
            &as_device(false),
            "laptop",
            &as_device(true),
        );
    }

    #[test]
    #[should_panic(expected = "a request from an owner as laptop-other-sync-2: Ok(New(2))")]
    fn an_authority_that_takes_a_request_under_a_publishers_id_fails_the_conformance_check() {
        let log = InProcessLog::new(super::bodies);
        let lax = Lax { log, stamps: false };
        conformance::an_id_naming_a_publisher_is_refused_but_for_its_devices_own_state(
            &lax, "laptop", &lax,
        );
    }

    /// Runs the check of an authority's people on one that lists `people` to
    /// an owner, `p-1`, and an operator, `p-2`.
    fn check_people(people: Value) {
        let log = InProcessLog::new(super::bodies);
        let lax = Lax { log, stamps: true };
        let listed = |you: &str| Some(serde_json::json!({"people": people, "you": you}));
        conformance::the_people_are_listed_alike_to_an_owner_and_an_operator(
            &lax,
            "laptop",
            listed("p-1"),
            listed("p-2"),
        );
    }

    #[test]
    fn a_list_of_everyone_passes_the_conformance_check_on_people() {
        check_people(serde_json::json!([
            {"id": "p-1", "name": "dana", "role": "owner", "github": "dana-gh"},
            {"id": "p-2", "name": "alice", "role": "operator", "github": null},
            {"id": "p-3", "name": "bob", "role": "operator", "removed_at": "2026-12-17T20:00:00Z"},
        ]));
    }

    #[test]
    #[should_panic(expected = "no one listed is you, \"p-2\"")]
    fn a_list_without_the_person_asking_fails_the_conformance_check() {
        check_people(serde_json::json!([{"id": "p-1", "name": "dana", "role": "owner"}]));
    }

    #[test]
    #[should_panic(expected = "devices of")]
    fn a_list_giving_more_than_people_fails_the_conformance_check() {
        check_people(serde_json::json!([
            {"id": "p-1", "name": "dana", "role": "owner", "devices": ["laptop"]},
            {"id": "p-2", "name": "alice", "role": "operator"},
        ]));
    }

    /// Panics on the first append of `alpha`'s `w5` while holding its lock, so
    /// every later append panics on the poisoned lock.
    struct PoisonsOnW5 {
        inner: std::sync::Mutex<InProcessLog>,
        fired: AtomicBool,
    }

    impl HerdLog for PoisonsOnW5 {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            let inner = self.inner.lock().unwrap();
            if (herd, write_id) == ("alpha", "w5") && !self.fired.swap(true, Ordering::SeqCst) {
                panic!("write of w5 failed");
            }
            inner.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.inner.lock().unwrap().read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
            self.inner.lock().unwrap().snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.inner.lock().unwrap().herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.inner.lock().unwrap().compact(herd, through)
        }
    }

    #[test]
    fn the_race_check_fails_naming_the_earliest_rounds_panic_instead_of_hanging() {
        let make = |fold: Fold| {
            Box::new(PoisonsOnW5 {
                inner: std::sync::Mutex::new(InProcessLog::new(fold)),
                fired: AtomicBool::new(false),
            }) as Box<dyn HerdLog>
        };
        let (done, outcome) = mpsc::channel();
        std::thread::spawn(move || {
            let check = || conformance::racing_retries_of_one_write_apply_once(&make);
            done.send(std::panic::catch_unwind(check)).ok();
        });
        let failure = outcome
            .recv_timeout(Duration::from_secs(60))
            .expect("the race check hung")
            .expect_err("the race check passed despite a panicking try");
        let message = failure
            .downcast_ref::<String>()
            .expect("a formatted message");
        // The root's text sorts after the poisoned lock's "called `Result::unwrap()` ...".
        let root_first = "earliest in w5: write of w5 failed | called ";
        assert!(message.contains(root_first), "{message}");
    }

    const POISONED: &str = "called `Result::unwrap()` on an `Err` value: PoisonError { .. }";

    /// Each racer's tries in round order, `""` for one that didn't panic.
    fn outcomes<const N: usize>(racers: &[[&str; N]]) -> Vec<Vec<Result<(), String>>> {
        let outcome = |text: &&str| match text.is_empty() {
            true => Ok(()),
            false => Err(text.to_string()),
        };
        let tries = |racer: &[&str; N]| racer.iter().map(outcome).collect();
        racers.iter().map(tries).collect()
    }

    #[test]
    fn a_race_report_lists_the_root_panic_before_the_poisoned_locks() {
        let racers = outcomes(&[[POISONED], ["write failed"], [POISONED]]);
        let report = conformance::panic_report(&racers).unwrap();
        let expected = format!("3 tries panicked, earliest in w1: write failed | {POISONED}");
        assert_eq!(report, expected);
    }

    #[test]
    fn a_race_report_names_the_earliest_round_whichever_racer_panicked_in_it() {
        let racers = outcomes(&[["", "", "late"], ["", "early", ""], ["", "", "late"]]);
        let report = conformance::panic_report(&racers).unwrap();
        assert_eq!(report, "3 tries panicked, earliest in w2: early");
    }

    #[test]
    fn a_race_with_no_panics_has_no_report() {
        assert_eq!(
            conformance::panic_report(&outcomes(&[["", ""], ["", ""]])),
            None
        );
    }
}
