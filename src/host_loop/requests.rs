//! The `request` events the host loop runs, and the `request.done` it answers each with (D277).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use crate::authority::{Authority, EmbeddedAuthority};
use crate::broker::{self, LiveSession, SpawnWaiter};
use crate::herd::Paths;
use crate::herd_log::{Appended, Event, Follow, Followed, HerdLog, LogError};
use crate::herdr::Herdr;
use crate::ledger::{AgentRecord, Process};
use crate::pause;
use crate::process::Procs;
use crate::requester::Requester;
use crate::serve::{Person, Role, Trust};

/// The exit code of a request refused without running anything.
pub const REFUSED: i32 = 2;

/// What the host loop runs requests with: this machine's own stores, herdr and credentials.
pub struct Desk<'a> {
    pub authority: EmbeddedAuthority,
    pub paths: &'a Paths,
    pub herdr: &'a (dyn Herdr + Sync),
    pub procs: &'a (dyn Procs + Sync),
    pub process: Process,
    pub claude_dir: Option<PathBuf>,
    pub live: LiveSession,
    pub spawn_waiter: SpawnWaiter,
    pub prs: &'a (dyn crate::github::PullRequests + Sync),
    pub lfs: &'a (dyn crate::lfs_lock::LockServers + Sync),
    pub people: People,
}

/// Who a request's `actor` can name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum People {
    /// The people in this host's `authority/devices.json`, as `serve` keeps them.
    Local,
    /// A remote authority's, which a host publishing to it can't read; every
    /// request runs as this host's own person, as an owner.
    Remote,
}

/// A request a client may send, as `docs/protocol.md` ("Requests") gives its body.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Tell { member: String, text: String },
    Feed { dry_run: bool, ready_timeout: u64 },
    Pause { reason: Option<String> },
    Resume,
    MarkRead,
}

impl Request {
    pub fn verb(&self) -> &'static str {
        match self {
            Request::Tell { .. } => "tell",
            Request::Feed { .. } => "feed",
            Request::Pause { .. } => "pause",
            Request::Resume => "resume",
            Request::MarkRead => "mark_read",
        }
    }

    pub fn body(&self) -> Value {
        let mut body = json!({"kind": "request", "verb": self.verb()});
        match self {
            Request::Tell { member, text } => {
                body["member"] = json!(member);
                body["text"] = json!(text);
            }
            Request::Feed {
                dry_run,
                ready_timeout,
            } => {
                body["dry_run"] = json!(dry_run);
                body["ready_timeout"] = json!(ready_timeout);
            }
            Request::Pause { reason } => body["reason"] = json!(reason),
            Request::Resume | Request::MarkRead => {}
        }
        body
    }

    /// The request `body` holds, or why it can't be run.
    pub fn parse(body: &Value) -> Result<Request, String> {
        let text = |key: &str| {
            body[key]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("a {} request needs {key}", body["verb"]))
        };
        match body["verb"].as_str() {
            Some("tell") => Ok(Request::Tell {
                member: text("member")?,
                text: text("text")?,
            }),
            Some("feed") => Ok(Request::Feed {
                dry_run: body["dry_run"].as_bool().unwrap_or(false),
                ready_timeout: body["ready_timeout"].as_u64().unwrap_or(60),
            }),
            Some("pause") => Ok(Request::Pause {
                reason: body["reason"].as_str().map(str::to_string),
            }),
            Some("resume") => Ok(Request::Resume),
            Some("mark_read") => Ok(Request::MarkRead),
            _ => Err(format!(
                "refused: the host runs only tell, feed, pause, resume and mark_read, not {}",
                body["verb"]
            )),
        }
    }
}

/// How a request ended, as its `request.done` carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub code: i32,
    pub message: String,
}

/// Who writes a host's events, as their write IDs show: `serve`, which is
/// the authority, or a device publishing its herds to a remote authority.
#[derive(Debug, Clone)]
pub enum Writer {
    Authority,
    Device(String),
}

impl Writer {
    /// The write ID of this writer's event `name`, such as `sync-4` or `done-12`.
    pub fn id(&self, name: &str) -> String {
        match self {
            Writer::Authority => format!("authority:{name}"),
            Writer::Device(device) => format!("{device}-{name}"),
        }
    }
}

/// Which herds another writer publishes, so a writer leaves them to it:
/// those whose log holds another's `adopt-<n>` or `sync-<n>` events and
/// none of its own. A herd no writer has published yet is read again.
#[derive(Default)]
pub struct Publishers(Mutex<BTreeMap<String, bool>>);

impl Publishers {
    /// Whether `herd`'s log is another writer's than `writer`.
    pub fn others(&self, writer: &Writer, log: &dyn HerdLog, herd: &str) -> Result<bool> {
        if let Some(&others) = self.0.lock().unwrap().get(herd) {
            return Ok(others);
        }
        let events = match log.read_after(herd, 0) {
            Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
            read => read,
        }
        .map_err(|e| anyhow!(e))?;
        let mine = writer.id("");
        let publishers: Vec<&str> = events
            .iter()
            .filter_map(|e| publisher(&e.write_id))
            .collect();
        let others = match publishers.contains(&mine.as_str()) {
            true => Some(false),
            false => publishers.first().map(|_| true),
        };
        if let Some(others) = others {
            self.0.lock().unwrap().insert(herd.into(), others);
        }
        Ok(others == Some(true))
    }
}

/// The writer's prefix of `write_id` when it names a published event, `<prefix>adopt-<n>` or `<prefix>sync-<n>`.
fn publisher(write_id: &str) -> Option<&str> {
    let numbered = write_id.trim_end_matches(|c: char| c.is_ascii_digit());
    if numbered.len() == write_id.len() {
        return None;
    }
    numbered
        .strip_suffix("adopt-")
        .or_else(|| numbered.strip_suffix("sync-"))
}

/// Finds the requests with no `request.done` yet of each herd defined here
/// or no other writer publishes, and runs each once, in `seq` order.
pub struct Requests {
    writer: Writer,
    publishers: Publishers,
    /// Where each herd's place is kept between runs, `<herd>.json`; `None` rereads every log from its start.
    store: Option<PathBuf>,
    /// Once set, no request is started; the one running finishes and is answered.
    stop: Arc<AtomicBool>,
    read: BTreeMap<String, u64>,
    waiting: BTreeMap<String, BTreeMap<u64, Value>>,
    /// Requests run whose `request.done` couldn't be appended yet, so they are never run again.
    unsent: BTreeMap<String, BTreeMap<u64, Value>>,
}

/// A herd's place in its log as [`Requests::new`] keeps it: every request
/// up to `cursor` is answered or in `unsent`.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Place {
    cursor: u64,
    unsent: BTreeMap<u64, Value>,
}

impl Requests {
    /// Answers as `writer`. Kept under `store`, each herd's place survives a
    /// restart, which then neither skips nor repeats a request.
    pub(super) fn new(writer: Writer, store: Option<PathBuf>) -> Self {
        Requests {
            writer,
            publishers: Publishers::default(),
            store,
            stop: Arc::default(),
            read: BTreeMap::new(),
            waiting: BTreeMap::new(),
            unsent: BTreeMap::new(),
        }
    }

    /// Stops starting requests once `stop` is set, so a stop never cuts one short.
    pub fn stopping(self, stop: Arc<AtomicBool>) -> Self {
        Requests { stop, ..self }
    }

    /// Runs what is waiting; returns each herd that failed, and why.
    pub fn pass(&mut self, log: &dyn HerdLog, desk: &Desk) -> Vec<String> {
        let herds = match log.herds() {
            Ok(herds) => herds,
            Err(e) => return vec![format!("the logs: {e}")],
        };
        let mut failed = vec![];
        let defined = desk.authority.herds().names().unwrap_or_else(|e| {
            failed.push(format!("the herd definitions: {e:#}"));
            vec![]
        });
        let stop = self.stop.clone();
        for herd in herds.iter().take_while(|_| !stop.load(Ordering::SeqCst)) {
            let theirs = match defined.contains(herd) {
                true => Ok(false),
                false => self.publishers.others(&self.writer, log, herd),
            };
            let ran = theirs.and_then(|theirs| match theirs {
                true => Ok(vec![]),
                false => self.herd(log, desk, herd),
            });
            match ran {
                Ok(dropped) => failed.extend(dropped.iter().map(|e| format!("{herd}: {e}"))),
                Err(e) => failed.push(format!("{herd}: {e:#}")),
            }
        }
        failed
    }

    /// Runs `herd`'s waiting requests; returns why each answer refused for good was dropped.
    fn herd(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        if !self.read.contains_key(herd) {
            self.load(herd)?;
        }
        let caught_up = self.catch_up(log, desk, herd);
        self.save(herd)?;
        caught_up
    }

    fn catch_up(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        self.read_new(log, herd)?;
        let mut dropped = self.send_unsent(log, herd)?;
        while !self.stop.load(Ordering::SeqCst)
            && let Some((seq, body)) = self.waiting.entry(herd.into()).or_default().pop_first()
        {
            let done = done_body(seq, &body, &desk.run(herd, &body));
            self.unsent
                .entry(herd.into())
                .or_default()
                .insert(seq, done);
            self.save(herd)?;
            dropped.extend(self.send_unsent(log, herd)?);
        }
        Ok(dropped)
    }

    fn read_new(&mut self, log: &dyn HerdLog, herd: &str) -> Result<()> {
        let cursor = self.read.get(herd).copied().unwrap_or(0);
        let events = match log.read_after(herd, cursor) {
            Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
            read => read,
        }
        .map_err(|e| anyhow!(e))?;
        let waiting = self.waiting.entry(herd.into()).or_default();
        let unsent = self.unsent.entry(herd.into()).or_default();
        for event in events {
            if let Some(request) = answered(&event, &self.writer) {
                waiting.remove(&request);
            } else if event.body["kind"] == "request" && !unsent.contains_key(&event.seq) {
                waiting.insert(event.seq, event.body);
            }
            self.read.insert(herd.into(), event.seq);
        }
        Ok(())
    }

    /// Sends the answers not yet sent, stopping at one that may yet land; one
    /// refused for good is dropped, so it can't hold up the rest, and returned.
    fn send_unsent(&mut self, log: &dyn HerdLog, herd: &str) -> Result<Vec<String>> {
        let unsent = self.unsent.entry(herd.into()).or_default();
        let mut dropped = vec![];
        while let Some((&seq, done)) = unsent.first_key_value() {
            match log.append(herd, &self.writer.id(&format!("done-{seq}")), done.clone()) {
                Ok(_) => {}
                Err(e) if may_not_have_landed(&e) || matches!(e, LogError::RateLimited { .. }) => {
                    return Err(anyhow!(e).context(format!("answer request {seq}")));
                }
                Err(e) => dropped.push(format!("answer request {seq}, dropped: {e}")),
            }
            unsent.pop_first();
        }
        Ok(dropped)
    }

    fn place_file(&self, herd: &str) -> Option<PathBuf> {
        Some(self.store.as_ref()?.join(format!("{herd}.json")))
    }

    fn load(&mut self, herd: &str) -> Result<()> {
        let place = match self.place_file(herd) {
            Some(path) if path.exists() => {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                serde_json::from_str(&text).with_context(|| format!("read {}", path.display()))?
            }
            _ => Place::default(),
        };
        self.read.insert(herd.into(), place.cursor);
        self.unsent.insert(herd.into(), place.unsent);
        Ok(())
    }

    fn save(&self, herd: &str) -> Result<()> {
        let Some(path) = self.place_file(herd) else {
            return Ok(());
        };
        let read = self.read.get(herd).copied().unwrap_or(0);
        let first_waiting = self.waiting.get(herd).and_then(|w| w.keys().next());
        let place = Place {
            cursor: first_waiting.map_or(read, |seq| seq - 1),
            unsent: self.unsent.get(herd).cloned().unwrap_or_default(),
        };
        crate::joined::write_replacing(&path, &serde_json::to_string(&place)?)
    }
}

/// Writes `request` to `herd`'s log as `write_id`, again under the same ID
/// when the write may not have landed, and waits up to `wait` for the host's
/// `request.done`. A request sent before under `write_id` isn't run again:
/// its answer comes back.
pub fn send(
    log: &dyn HerdLog,
    follow: &dyn Fn(&str, u64) -> Box<dyn Follow>,
    herd: &str,
    write_id: &str,
    request: &Request,
    wait: Duration,
) -> Result<Done> {
    let seq = append_retrying(log, herd, write_id, request.body())?;
    let host =
        publisher_of(log, herd).map_err(|e| anyhow!(e).context(format!("read herd {herd}")))?;
    let deadline = Instant::now() + wait;
    let not_yet = || {
        anyhow!(
            "the host hasn't answered request {seq} in herd {herd} yet; \
             it runs it once, and `loopherd watch` shows when it's done"
        )
    };
    let (sent, received) = mpsc::channel();
    let mut follow = follow(herd, seq);
    let answerer = host.clone();
    // Detached: a socket's follow blocks until its next event, which mustn't hold up giving up.
    std::thread::spawn(move || {
        loop {
            let next = follow.next();
            let last = next.is_err();
            let answered = matches!(&next, Ok(Followed::Event(e)) if answers(e, seq, &answerer));
            if sent.send(next).is_err() || last || answered {
                return;
            }
        }
    });
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match received.recv_timeout(left) {
            Ok(Ok(Followed::Event(event))) if answers(&event, seq, &host) => {
                return Ok(Done {
                    code: event.body["code"].as_i64().unwrap_or(1) as i32,
                    message: event.body["message"].as_str().unwrap_or_default().into(),
                });
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(anyhow!(e).context(format!("follow herd {herd}"))),
            Err(_) => return Err(not_yet()),
        }
    }
}

/// Makes this run's write IDs: the device's name, a random part and a counter (`docs/protocol.md`, "Write IDs").
pub struct WriteIds {
    prefix: String,
    count: u32,
}

impl WriteIds {
    pub fn new(device: &str) -> Self {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).expect("the system's random source");
        WriteIds {
            prefix: format!("{device}-{}", crate::serve::hex(&bytes)),
            count: 0,
        }
    }

    pub fn next_id(&mut self) -> String {
        self.count += 1;
        format!("{}-{:04}", self.prefix, self.count)
    }
}

/// Whether `event` is the host's answer to request `seq`.
pub(crate) fn answers(event: &Event, seq: u64, host: &Writer) -> bool {
    answered(event, host) == Some(seq)
}

/// The request `event` answers, if it is a `request.done` from `host`, the
/// writer that publishes the herd: one another device wrote answers nothing.
fn answered(event: &Event, host: &Writer) -> Option<u64> {
    let body = &event.body;
    let by_host = match host {
        Writer::Authority => event.write_id.starts_with("authority:"),
        Writer::Device(device) => {
            !event.write_id.starts_with("authority:") && body["actor"]["device"] == device.as_str()
        }
    };
    match body["kind"] == "request.done" && by_host {
        true => body["request"].as_u64(),
        false => None,
    }
}

/// The writer that publishes `herd`, whose answers alone count: the last whose
/// `adopt-<n>` or `sync-<n>` events its log holds, else the authority itself.
pub fn publisher_of(log: &dyn HerdLog, herd: &str) -> Result<Writer, LogError> {
    let events = match log.read_after(herd, 0) {
        Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
        Err(LogError::UnknownHerd(_)) => Ok(vec![]),
        read => read,
    }?;
    let last = events.iter().rev().find_map(|e| publisher(&e.write_id));
    Ok(match last.and_then(|prefix| prefix.strip_suffix('-')) {
        Some(device) if last != Some("authority:") => Writer::Device(device.into()),
        _ => Writer::Authority,
    })
}

/// Retries of a write that may not have landed, and of one refused as `rate_limited`.
const UNSURE_RETRIES: u32 = 2;
const RATE_LIMITED_RETRIES: u32 = 4;
/// A missing `retry_after_ms` still waits the least; one over the most fails the command rather than hang it or resend early.
const RATE_LIMITED_MIN_WAIT: Duration = Duration::from_millis(100);
const RATE_LIMITED_MAX_WAIT: Duration = Duration::from_secs(30);

/// Sends the write again under `write_id` while it may not have landed, and
/// after each `rate_limited` once its `retry_after_ms` has passed, never sooner.
fn append_retrying(log: &dyn HerdLog, herd: &str, write_id: &str, body: Value) -> Result<u64> {
    let (mut unsure, mut rate_limited) = (0, 0);
    loop {
        match log.append(herd, write_id, body.clone()) {
            Ok(Appended::New(seq) | Appended::Duplicate(seq)) => return Ok(seq),
            Err(LogError::RateLimited { retry_after_ms, .. })
                if rate_limited < RATE_LIMITED_RETRIES
                    && Duration::from_millis(retry_after_ms) <= RATE_LIMITED_MAX_WAIT =>
            {
                rate_limited += 1;
                let wait = Duration::from_millis(retry_after_ms);
                std::thread::sleep(wait.max(RATE_LIMITED_MIN_WAIT));
            }
            Err(e) if unsure < UNSURE_RETRIES && may_not_have_landed(&e) => {
                unsure += 1;
                std::thread::sleep(Duration::from_millis(200) * unsure);
            }
            Err(e) => return Err(anyhow!(e).context(format!("send the request to herd {herd}"))),
        }
    }
}

/// A failure after which the write may or may not be in the log; a refusal is neither.
fn may_not_have_landed(error: &LogError) -> bool {
    match error {
        LogError::Internal(_) => true,
        LogError::Transport(message) => !["forbidden:", "unauthorized:"]
            .iter()
            .any(|code| message.starts_with(code)),
        _ => false,
    }
}

fn done_body(seq: u64, request: &Value, done: &Done) -> Value {
    json!({
        "kind": "request.done",
        "request": seq,
        "verb": request["verb"],
        "code": done.code,
        "message": done.message,
    })
}

impl Desk<'_> {
    /// Runs `body`, a request in `herd`'s log, on this host.
    pub fn run(&self, herd: &str, body: &Value) -> Done {
        let request = match Request::parse(body) {
            Ok(request) => request,
            Err(why) => {
                return Done {
                    code: REFUSED,
                    message: why,
                };
            }
        };
        let mut kept = Kept::default();
        let actor = match self.actor(body) {
            Ok(actor) => actor,
            Err(e) => {
                return Done {
                    code: 1,
                    message: format!("{e:#}"),
                };
            }
        };
        let ran = match request {
            Request::Tell { member, text } => self.tell(herd, &member, text, &actor, &mut kept),
            Request::Feed {
                dry_run,
                ready_timeout,
            } => {
                let op = broker::Op::Feed {
                    herd: herd.into(),
                    dry_run,
                    ready_timeout_secs: ready_timeout,
                };
                self.op(&op, Some(actor.requester), &mut kept)
            }
            Request::Pause { reason } => self.pause(herd, reason.as_deref(), &mut kept),
            Request::Resume => self.resume(herd, &mut kept),
            Request::MarkRead => {
                kept.0.push(
                    "nothing to change on the host: each device keeps its own read place (D277)"
                        .into(),
                );
                Ok(0)
            }
        };
        let code = ran.unwrap_or_else(|e| {
            kept.0.push(format!("{e:#}"));
            1
        });
        Done {
            code,
            message: kept.0.join("\n"),
        }
    }

    fn tell(
        &self,
        herd: &str,
        member: &str,
        text: String,
        actor: &Actor,
        kept: &mut Kept,
    ) -> Result<i32> {
        let entries = self.authority.ledger().entries()?;
        let Some(record) = entries
            .get(member)
            .filter(|record| record.herd.as_deref() == Some(herd))
        else {
            kept.0
                .push(format!("refused: {member} isn't a member of herd {herd}"));
            return Ok(REFUSED);
        };
        let people = self.people()?;
        if record.attended.is_some() && !actor.may_steer(record, &people) {
            let starter = starter_name(record, self.paths.config_dir());
            kept.0.push(format!(
                "refused: {member} is attended by {starter}; only {starter} or an owner may tell it"
            ));
            return Ok(REFUSED);
        }
        let op = broker::Op::Tell {
            name: member.into(),
            text,
        };
        self.op(&op, Some(actor.requester.clone()), kept)
    }

    fn people(&self) -> Result<Vec<Person>> {
        let trust = Trust::at(self.paths.config_dir().join("authority"));
        Ok(trust
            .people()?
            .into_iter()
            .map(|view| view.person)
            .collect())
    }

    /// Who sent `body`: the `actor` `serve` stamped on it from the token. A
    /// request with none was written on the host, and one through a remote
    /// authority names people this host can't read: each is the host's own person.
    fn actor(&self, body: &Value) -> Result<Actor> {
        let id = body["actor"]["person"].as_str();
        let Some(id) = id.filter(|_| self.people == People::Local) else {
            return Ok(Actor {
                requester: Requester::host(self.paths.config_dir()),
                role: Role::Owner,
            });
        };
        let people = self.people()?;
        let person = people
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| anyhow!("no person has ID {id}, which sent the request"))?;
        Ok(Actor {
            requester: Requester::of(person),
            role: person.role,
        })
    }

    fn pause(&self, herd: &str, reason: Option<&str>, kept: &mut Kept) -> Result<i32> {
        let paused = self.authority.paused();
        let herds = pause::Herds::One(herd);
        let done = pause::pause(self.paths, paused, herds, reason, SystemTime::now())?;
        kept.0.extend(done.lines);
        Ok(done.code)
    }

    fn resume(&self, herd: &str, kept: &mut Kept) -> Result<i32> {
        let a = &self.authority;
        let done = pause::resume(
            self.paths,
            a.paused(),
            a.ledger(),
            a.mailboxes(),
            &a.watch_locks(),
            a.handoffs(),
            pause::Herds::One(herd),
        )?;
        kept.0.extend(done.lines);
        Ok(done.code)
    }

    fn op(&self, op: &broker::Op, requester: Option<Requester>, kept: &mut Kept) -> Result<i32> {
        let mut authority = self.authority.clone();
        let a = self.authority.clone();
        let mut ctx = broker::Ctx {
            herdr: self.herdr,
            ledger: authority.ledger_mut(),
            shepherd: a.shepherd(),
            mailboxes: a.mailboxes(),
            handoffs: a.handoffs(),
            paused: a.paused(),
            locks: a.locks(),
            gates: a.gates(),
            paths: self.paths,
            procs: self.procs,
            claude_dir: self.claude_dir.clone(),
            caller: broker::Caller {
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: self.process,
                lead: None,
                requested: None,
                requester,
            },
            live: self.live,
            spawn_waiter: self.spawn_waiter,
            prs: self.prs,
            lfs: self.lfs,
        };
        broker::run(&mut ctx, None, op, kept)
    }
}

/// The person who sent a request, as the host's trust knows them now.
struct Actor {
    requester: Requester,
    role: Role,
}

impl Actor {
    /// Whether this person may tell or retire `record`, an attended member:
    /// they started it, or they are an owner (D278 item 4).
    fn may_steer(&self, record: &AgentRecord, people: &[Person]) -> bool {
        let started_by = match &record.started_by {
            Some(started_by) => Some(started_by.person.as_str()),
            None => owner(people).map(|p| p.id.as_str()),
        };
        self.role == Role::Owner
            || (self.requester.person.is_some() && self.requester.person.as_deref() == started_by)
    }
}

/// A member with no `started_by` is the host's owner person's.
fn owner(people: &[Person]) -> Option<&Person> {
    people
        .iter()
        .find(|p| p.role == Role::Owner && p.removed_at.is_none())
}

/// The name of the person who started `record`.
fn starter_name(record: &AgentRecord, config_dir: &std::path::Path) -> String {
    match &record.started_by {
        Some(started_by) => started_by.name.clone(),
        None => Requester::host(config_dir).name,
    }
}

/// A request's output, one line per `out` or `err`, in the order made.
#[derive(Default)]
struct Kept(Vec<String>);

impl broker::Sink for Kept {
    fn out(&mut self, text: &str) {
        self.0.push(text.into());
    }

    fn err(&mut self, text: &str) {
        self.0.push(text.into());
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use crate::herd_log::{Follow, Followed, InProcessLog};
    use crate::herdr::fake::FakeHerdr;
    use crate::subagent_view::screens::MAIN_VIEW;

    const PANE: &str = "w9:p9";
    const GRILL_PANE: &str = "w9:p8";

    struct Host {
        dir: tempfile::TempDir,
        paths: Paths,
        herdr: FakeHerdr,
        log: Arc<InProcessLog>,
    }

    impl Host {
        /// Herd `alpha` with live member `lh-1`, and herd `beta` with none.
        fn new() -> Host {
            let dir = tempfile::tempdir().unwrap();
            let mut authority = EmbeddedAuthority::at(dir.path());
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            let definition = format!(
                "repo = {:?}\n\
                 [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
                 [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 2\n",
                repo.to_str().unwrap()
            );
            for herd in ["alpha", "beta"] {
                authority.herds().create(herd, &definition, &[]).unwrap();
            }
            authority
                .ledger_mut()
                .record(member("lh-1", "alpha"))
                .unwrap();
            let herdr = FakeHerdr::new(&[("w9", "desk")])
                .with_agent("lh-1")
                .with_live_agent(Some("grill-1"), None, GRILL_PANE);
            herdr.set_screen(PANE, MAIN_VIEW);
            herdr.set_screen(GRILL_PANE, MAIN_VIEW);
            Host {
                paths: Paths::under(dir.path()),
                dir,
                herdr,
                log: Arc::new(InProcessLog::new(crate::herd_state::fold)),
            }
        }

        fn desk(&self) -> Desk<'_> {
            Desk {
                authority: EmbeddedAuthority::at(self.dir.path()),
                paths: &self.paths,
                herdr: &self.herdr,
                procs: &crate::process::ProcFs,
                process: me(),
                claude_dir: None,
                live: |session| session.to_string(),
                spawn_waiter: |_, _| Ok(()),
                prs: &NO_PRS,
                lfs: &crate::lfs_lock::GitLfs,
                people: People::Local,
            }
        }

        fn send(&self, herd: &str, write_id: &str, body: Value) {
            self.log.append(herd, write_id, body).unwrap();
        }

        fn pass(&self, requests: &mut Requests) {
            let failed = requests.pass(&*self.log, &self.desk());
            assert!(failed.is_empty(), "{failed:?}");
        }

        /// Each `request.done` in `herd`'s log, with the write ID the authority gave it.
        fn dones(&self, herd: &str) -> Vec<(String, Value)> {
            self.log
                .read_after(herd, 0)
                .unwrap()
                .into_iter()
                .filter(|e| e.body["kind"] == "request.done")
                .map(|e| (e.write_id, e.body))
                .collect()
        }

        fn follows(&self) -> impl Fn(&str, u64) -> Box<dyn Follow> {
            let log = self.log.clone();
            move |herd, cursor| {
                Box::new(Polling {
                    log: log.clone(),
                    herd: herd.into(),
                    cursor,
                })
            }
        }

        fn state(&self) -> &Path {
            self.dir.path()
        }
    }

    const NO_PRS: crate::github::fake::FakePrs =
        crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));

    fn me() -> Process {
        let pid = std::process::id();
        let start = crate::process::ProcFs.start(pid).unwrap();
        Process { pid, start }
    }

    fn member(name: &str, herd: &str) -> crate::ledger::AgentRecord {
        serde_json::from_value(json!({
            "name": name, "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "herd": herd,
        }))
        .unwrap()
    }

    #[test]
    fn a_tell_sent_twice_with_one_write_id_prompts_once_and_is_done_once() {
        let host = Host::new();
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"});
        host.send("alpha", "laptop-1", tell.clone());
        host.send("alpha", "laptop-1", tell);
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        host.pass(&mut requests);
        assert_eq!(
            host.herdr.prompts(),
            [("lh-1".to_string(), "rebase".to_string())]
        );
        assert_eq!(
            host.dones("alpha"),
            [(
                "authority:done-1".to_string(),
                json!({
                    "kind": "request.done", "request": 1, "verb": "tell",
                    "code": 0, "message": "told lh-1; it's working",
                })
            )]
        );
    }

    /// The one `request.done` of `herd`'s log, as `(code, message)`.
    fn done_of(host: &Host, herd: &str) -> (i64, String) {
        let dones = host.dones(herd);
        assert_eq!(dones.len(), 1, "{dones:?}");
        let body = &dones[0].1;
        (
            body["code"].as_i64().unwrap(),
            body["message"].as_str().unwrap().to_string(),
        )
    }

    #[test]
    fn a_pause_then_a_resume_pause_and_resume_the_requests_herd_alone() {
        let host = Host::new();
        let mut requests = Requests::new(Writer::Authority, None);
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "pause", "reason": "lunch"}),
        );
        host.pass(&mut requests);
        let paused = host
            .desk()
            .authority
            .paused()
            .read("alpha")
            .pause()
            .unwrap();
        assert_eq!(paused.reason.as_deref(), Some("lunch"));
        assert!(
            host.desk()
                .authority
                .paused()
                .read("beta")
                .pause()
                .is_none()
        );
        assert_eq!(host.dones("alpha")[0].1["code"], 0);

        host.send(
            "alpha",
            "laptop-2",
            json!({"kind": "request", "verb": "resume"}),
        );
        host.pass(&mut requests);
        assert!(
            host.desk()
                .authority
                .paused()
                .read("alpha")
                .pause()
                .is_none()
        );
        let resumed = &host.dones("alpha")[1].1;
        assert_eq!(
            (&resumed["request"], &resumed["verb"], &resumed["code"]),
            (&json!(3), &json!("resume"), &json!(0))
        );
    }

    #[test]
    fn a_verb_outside_the_five_is_refused_and_runs_nothing() {
        let host = Host::new();
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "retire", "member": "lh-1"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        let (code, message) = done_of(&host, "alpha");
        assert_eq!(code, 2);
        assert!(message.starts_with("refused:"), "{message}");
        assert_eq!(host.herdr.mutations(), 0);
        assert!(!host.desk().authority.ledger().entries().unwrap()["lh-1"].retired);
    }

    #[test]
    fn a_tell_to_a_member_of_another_herd_is_refused() {
        let host = Host::new();
        host.send(
            "beta",
            "laptop-1",
            json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "hi"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(
            done_of(&host, "beta"),
            (2, "refused: lh-1 isn't a member of herd beta".into())
        );
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn a_feed_runs_the_herds_feed_on_the_host() {
        let host = Host::new();
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        let (code, message) = done_of(&host, "alpha");
        assert_eq!(
            (code, message.as_str()),
            (0, "alpha: 0 retired, 0 added, 0 skipped, 0 errors")
        );
    }

    /// Owner `olive`, and operators `alice` (with a linked login) and `bob`.
    fn with_people(host: &Host) {
        let authority = host.state().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        let people = json!({"people": [
            {"id": "p-olive", "name": "olive", "role": "owner"},
            {"id": "p-alice", "name": "alice", "role": "operator", "github": "alice-gh"},
            {"id": "p-bob", "name": "bob", "role": "operator"},
        ]});
        std::fs::write(authority.join("devices.json"), people.to_string()).unwrap();
    }

    fn from(person: &str, mut request: Value) -> Value {
        request["actor"] = json!({"person": person, "device": "phone"});
        request
    }

    #[test]
    fn a_fed_member_is_started_by_the_person_whose_request_fed_it() {
        let host = Host::new();
        with_people(&host);
        let definition = format!(
            "repo = {:?}\nworkspace = \"desk\"\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\n\
             prompt = \"review {{number}} for {{requested_by}}\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"echo 7\"\nmax = 2\n",
            host.state().join("repo").to_str().unwrap()
        );
        let authority = EmbeddedAuthority::at(host.state());
        authority.herds().create("gamma", &definition, &[]).unwrap();
        let feed = json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        host.send("gamma", "phone-1", from("p-alice", feed));
        host.pass(&mut Requests::new(Writer::Authority, None));

        let (code, message) = done_of(&host, "gamma");
        assert_eq!(code, 0, "{message}");
        let entries = host.desk().authority.ledger().entries().unwrap();
        let started_by = entries["pr-7"].started_by.clone().unwrap();
        assert_eq!(
            (started_by.person.as_str(), started_by.name.as_str()),
            ("p-alice", "alice")
        );
        assert_eq!(
            host.herdr.prompts().last().unwrap().1,
            "review 7 for alice (@alice-gh)"
        );
    }

    fn attended_by(host: &Host, person: &str, name: &str) {
        let mut record = member("grill-1", "alpha");
        record.pane_id = GRILL_PANE.into();
        record.attended = Some(crate::ledger::Attended { return_pane: None });
        record.started_by = Some(crate::ledger::StartedBy {
            person: person.into(),
            name: name.into(),
        });
        let mut authority = EmbeddedAuthority::at(host.state());
        authority.ledger_mut().record(record).unwrap();
    }

    fn tell_grill() -> Value {
        json!({"kind": "request", "verb": "tell", "member": "grill-1", "text": "go on"})
    }

    #[test]
    fn an_attended_member_is_told_only_by_its_starter_or_an_owner() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-alice", "alice");
        let mut requests = Requests::new(Writer::Authority, None);
        for (n, person) in ["p-bob", "p-alice", "p-olive"].into_iter().enumerate() {
            host.send("alpha", &format!("phone-{n}"), from(person, tell_grill()));
        }
        host.pass(&mut requests);

        let answers: Vec<(i64, String)> = host
            .dones("alpha")
            .into_iter()
            .map(|(_, done)| {
                (
                    done["code"].as_i64().unwrap(),
                    done["message"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            answers[0],
            (
                2,
                "refused: grill-1 is attended by alice; only alice or an owner may tell it".into()
            )
        );
        assert_eq!(answers[1].0, 0, "{answers:?}");
        assert_eq!(answers[2].0, 0, "{answers:?}");
        assert_eq!(host.herdr.prompts().len(), 2);
    }

    #[test]
    fn an_attended_member_started_on_the_host_is_the_owners_to_tell() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-olive", "olive");
        host.send("alpha", "phone-1", from("p-bob", tell_grill()));
        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(done_of(&host, "alpha").0, 2);
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn mark_read_changes_nothing_on_the_host() {
        let host = Host::new();
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "mark_read"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        let (code, message) = done_of(&host, "alpha");
        assert_eq!(code, 0);
        assert!(
            message.contains("each device keeps its own read place"),
            "{message}"
        );
        assert!(!host.state().join("reports/.cursor").exists());
    }

    #[test]
    fn a_request_answered_before_a_restart_is_not_run_again() {
        let host = Host::new();
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"});
        host.send("alpha", "laptop-1", tell);
        host.pass(&mut Requests::new(Writer::Authority, None));
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.herdr.prompts().len(), 1);
        assert_eq!(host.dones("alpha").len(), 1);
    }

    /// Follows an in-process log by asking it again every few milliseconds.
    struct Polling {
        log: Arc<InProcessLog>,
        herd: String,
        cursor: u64,
    }

    impl Follow for Polling {
        fn next(&mut self) -> Result<Followed, LogError> {
            std::thread::sleep(std::time::Duration::from_millis(5));
            match self
                .log
                .read_after(&self.herd, self.cursor)?
                .into_iter()
                .next()
            {
                Some(event) => {
                    self.cursor = event.seq;
                    Ok(Followed::Event(event))
                }
                None => Ok(Followed::CaughtUp(self.cursor)),
            }
        }
    }

    #[test]
    fn a_laptop_that_sends_a_tell_twice_gets_one_answer_and_the_member_one_prompt() {
        let host = Host::new();
        let tell = Request::Tell {
            member: "lh-1".into(),
            text: "rebase".into(),
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let answers = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut requests = Requests::new(Writer::Authority, None);
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    host.pass(&mut requests);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            let follow = host.follows();
            let wait = std::time::Duration::from_secs(10);
            let answers: Vec<Done> = (0..2)
                .map(|_| send(&*host.log, &follow, "alpha", "laptop-1", &tell, wait).unwrap())
                .collect();
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            answers
        });
        let told = Done {
            code: 0,
            message: "told lh-1; it's working".into(),
        };
        assert_eq!(answers, [told.clone(), told]);
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_laptop_gives_up_waiting_when_the_host_never_answers() {
        let host = Host::new();
        let follow = host.follows();
        let wait = std::time::Duration::from_millis(50);
        let error = send(
            &*host.log,
            &follow,
            "alpha",
            "laptop-1",
            &Request::Resume,
            wait,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("request 1"), "{error}");
    }

    #[test]
    fn a_rate_limited_request_is_sent_again_under_its_write_id_after_retry_after_ms() {
        let too_fast = || LogError::RateLimited {
            write_id: "laptop-1".into(),
            retry_after_ms: 100,
        };
        let log = crate::test_fakes::RefusingLog::new([too_fast(), too_fast()]);
        let wait = std::time::Duration::from_secs(10);

        let done = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            wait,
        )
        .unwrap();

        assert_eq!(done.code, 0);
        assert_eq!(log.tried_ids(), ["laptop-1", "laptop-1", "laptop-1"]);
        let tries = log.tries.lock().unwrap();
        for pair in tries.windows(2) {
            let waited = pair[1].1 - pair[0].1;
            assert!(
                waited >= std::time::Duration::from_millis(100),
                "{waited:?}"
            );
        }
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 1);
    }

    #[test]
    fn a_request_still_rate_limited_after_four_retries_fails_naming_its_write_id() {
        let too_fast = || LogError::RateLimited {
            write_id: "laptop-1".into(),
            retry_after_ms: 0,
        };
        let log = crate::test_fakes::RefusingLog::new(std::iter::repeat_with(too_fast).take(5));
        let wait = std::time::Duration::from_secs(10);

        let error = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            wait,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "send the request to herd alpha: the authority refused write \"laptop-1\" \
             with rate_limited; retry after 0 ms"
        );
        assert_eq!(log.tried_ids(), ["laptop-1"; 5]);
        let tries = log.tries.lock().unwrap();
        for pair in tries.windows(2) {
            let waited = pair[1].1 - pair[0].1;
            assert!(
                waited >= std::time::Duration::from_millis(100),
                "{waited:?}"
            );
        }
    }

    #[test]
    fn a_request_rate_limited_for_longer_than_the_client_waits_fails_at_once_and_is_not_sent_early()
    {
        let log = crate::test_fakes::RefusingLog::new([LogError::RateLimited {
            write_id: "laptop-1".into(),
            retry_after_ms: 60_000,
        }]);
        let wait = std::time::Duration::from_secs(10);
        let started = std::time::Instant::now();

        let error = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            wait,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "send the request to herd alpha: the authority refused write \"laptop-1\" \
             with rate_limited; retry after 60000 ms"
        );
        assert_eq!(log.tried_ids(), ["laptop-1"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_request_over_a_quota_fails_at_once_naming_its_write_id_and_is_not_sent_again() {
        let log = crate::test_fakes::RefusingLog::new([LogError::QuotaExceeded {
            write_id: "laptop-1".into(),
            message: "20 herds per account".into(),
        }]);
        let wait = std::time::Duration::from_secs(10);

        let error = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            wait,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "send the request to herd alpha: the authority refused write \"laptop-1\" \
             with quota_exceeded: 20 herds per account"
        );
        assert_eq!(log.tried_ids(), ["laptop-1"]);
    }

    /// A remote authority as the host sees it: it stamps each `request` and
    /// `request.done` with the writing device, and drops answers while `refusing`.
    struct Remote {
        log: Arc<InProcessLog>,
        refusal: std::sync::Mutex<Option<String>>,
    }

    impl Remote {
        fn over(host: &Host) -> Remote {
            Remote {
                log: host.log.clone(),
                refusal: None.into(),
            }
        }

        /// Refuses each answer with `refusal`, a transport failure's message, until given `None`.
        fn refuse_answers(&self, refusal: Option<&str>) {
            *self.refusal.lock().unwrap() = refusal.map(str::to_string);
        }
    }

    impl HerdLog for Remote {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            mut body: Value,
        ) -> Result<Appended, LogError> {
            let device = match body["kind"].as_str() {
                Some("request") => write_id.split('-').next().unwrap_or_default(),
                Some("request.done") if self.refusal.lock().unwrap().is_some() => {
                    let refusal = self.refusal.lock().unwrap().clone().unwrap();
                    return Err(LogError::Transport(refusal));
                }
                Some("request.done") => "desktop",
                _ => return self.log.append(herd, write_id, body),
            };
            body["actor"] = json!({"person": "p-owner", "device": device});
            self.log.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    fn hosting(host: &Host) -> Requests {
        Requests::new(
            Writer::Device("desktop".into()),
            Some(host.state().join("authority/host")),
        )
    }

    fn remote_desk(host: &Host) -> Desk<'_> {
        Desk {
            people: People::Remote,
            ..host.desk()
        }
    }

    fn tell(text: &str) -> Value {
        json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": text})
    }

    #[test]
    fn a_host_on_a_remote_authority_answers_under_its_own_write_id_once_across_a_restart() {
        let host = Host::new();
        let remote = Remote::over(&host);
        remote.append("alpha", "laptop-1", tell("rebase")).unwrap();
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());

        assert_eq!(host.herdr.prompts().len(), 1);
        assert_eq!(
            host.dones("alpha"),
            [(
                "desktop-done-1".to_string(),
                json!({
                    "kind": "request.done", "request": 1, "verb": "tell",
                    "code": 0, "message": "told lh-1; it's working",
                    "actor": {"person": "p-owner", "device": "desktop"},
                })
            )]
        );
    }

    #[test]
    fn a_restart_sends_an_answer_that_never_landed_and_runs_what_waited_behind_it_once() {
        let host = Host::new();
        let remote = Remote::over(&host);
        remote.append("alpha", "laptop-1", tell("first")).unwrap();
        remote.append("alpha", "laptop-2", tell("second")).unwrap();
        remote.refuse_answers(Some("connection reset"));
        assert_eq!(hosting(&host).pass(&remote, &remote_desk(&host)).len(), 1);

        remote.refuse_answers(None);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());

        let prompts: Vec<String> = host.herdr.prompts().into_iter().map(|(_, p)| p).collect();
        assert_eq!(prompts, ["first", "second"]);
        let answered: Vec<(String, Value)> = host
            .dones("alpha")
            .into_iter()
            .map(|(id, body)| (id, body["request"].clone()))
            .collect();
        assert_eq!(
            answered,
            [
                ("desktop-done-1".to_string(), json!(1)),
                ("desktop-done-2".to_string(), json!(2)),
            ]
        );
    }

    #[test]
    fn an_answer_refused_for_good_is_dropped_and_the_requests_behind_it_still_run() {
        let host = Host::new();
        let remote = Remote::over(&host);
        remote.append("alpha", "laptop-1", tell("first")).unwrap();
        remote.append("alpha", "laptop-2", tell("second")).unwrap();
        remote.refuse_answers(Some("forbidden: an operator may not answer a request"));
        let failed = hosting(&host).pass(&remote, &remote_desk(&host));
        assert_eq!(failed.len(), 2, "{failed:?}");
        assert!(failed[0].contains("forbidden"), "{failed:?}");

        remote.refuse_answers(None);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(host.herdr.prompts().len(), 2);
        assert_eq!(host.dones("alpha"), []);
    }

    #[test]
    fn a_stop_asked_for_mid_run_finishes_that_request_and_a_restart_runs_only_the_next() {
        let host = Host::new();
        let runs = host.state().join("runs");
        let definition = format!(
            "repo = {:?}\n[template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"p\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"echo run >> '{}'; sleep 1\"\nmax = 2\n",
            host.state().join("repo").to_str().unwrap(),
            runs.to_str().unwrap().replace('\\', "/"),
        );
        EmbeddedAuthority::at(host.state())
            .herds()
            .create("gamma", &definition, &[])
            .unwrap();
        let remote = Remote::over(&host);
        let feed = json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        remote.append("gamma", "laptop-1", feed.clone()).unwrap();
        remote.append("gamma", "laptop-2", feed).unwrap();
        let ran = || {
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|scope| {
            let stopping = hosting(&host).stopping(stop.clone());
            let runner = scope.spawn(|| {
                let mut stopping = stopping;
                stopping.pass(&remote, &remote_desk(&host))
            });
            let given_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while ran() == 0 {
                assert!(std::time::Instant::now() < given_up, "the feed never ran");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(runner.join().unwrap(), Vec::<String>::new());
        });
        let answered = |host: &Host| -> Vec<Value> {
            host.dones("gamma")
                .into_iter()
                .map(|(_, d)| d["request"].clone())
                .collect()
        };
        assert_eq!((ran(), answered(&host)), (1, vec![json!(1)]));

        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!((ran(), answered(&host)), (2, vec![json!(1), json!(2)]));
    }

    fn answered_by(device: &str, request: u64) -> Value {
        json!({
            "kind": "request.done", "request": request, "verb": "tell", "code": 0, "message": "not run",
            "actor": {"person": "p-owner", "device": device},
        })
    }

    #[test]
    fn another_owner_devices_answer_cancels_nothing_on_a_served_herd() {
        let host = Host::new();
        host.send("alpha", "laptop-1", tell("rebase"));
        host.send("alpha", "laptop-done-1", answered_by("laptop", 1));
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn only_the_publishers_answer_counts_on_a_hosted_herd() {
        let host = Host::new();
        let remote = Remote::over(&host);
        let published = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        remote
            .append("alpha", "desktop-adopt-1", published)
            .unwrap();
        remote.append("alpha", "laptop-1", tell("rebase")).unwrap();
        host.send("alpha", "phone-done-2", answered_by("phone", 2));
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(host.herdr.prompts().len(), 1);

        let follow = host.follows();
        let wait = std::time::Duration::from_secs(10);
        let request = Request::Tell {
            member: "lh-1".into(),
            text: "rebase".into(),
        };
        let done = send(&remote, &follow, "alpha", "laptop-1", &request, wait).unwrap();
        assert_eq!(done.message, "told lh-1; it's working");
    }

    #[test]
    fn an_answer_a_device_wrote_that_its_authority_did_not_stamp_answers_nothing() {
        let host = Host::new();
        host.send("alpha", "laptop-1", tell("rebase"));
        host.send(
            "alpha",
            "laptop-2",
            json!({"kind": "request.done", "request": 1, "verb": "tell", "code": 0, "message": "forged"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn requests_to_a_herd_another_writer_adopted_are_left_to_it() {
        let host = Host::new();
        let adopted = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        host.send("gamma", "desktop-adopt-1", adopted);
        host.send(
            "gamma",
            "laptop-1",
            json!({"kind": "request", "verb": "resume"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.dones("gamma"), []);
    }

    #[test]
    fn a_laptop_joined_to_the_remote_a_desktop_publishes_to_sees_its_herds_and_tells_its_member() {
        use super::super::mirror::Mirror;
        use crate::authority::Authority;
        use crate::serve::{Certificate, RemoteLog};

        let host = Host::new();
        let remote_dir = tempfile::tempdir().unwrap();
        let authority = remote_dir.path().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        let devices = json!({"devices": [
            {"name": "desktop", "token_sha256": crate::serve::token_sha256("tok-desktop")},
            {"name": "laptop", "token_sha256": crate::serve::token_sha256("tok-laptop")},
        ]});
        std::fs::write(authority.join("devices.json"), devices.to_string()).unwrap();
        let running = crate::serve::start(crate::serve::Config {
            listen: vec!["127.0.0.1:0".parse().unwrap()],
            dir: authority,
            log: Arc::new(InProcessLog::new(crate::herd_state::fold)),
            head_timeout: crate::serve::HEAD_TIMEOUT,
        })
        .unwrap();
        let device = |token: &str| {
            let pin = Certificate::Pinned(running.fingerprint());
            RemoteLog::new(running.addrs()[0].into(), pin, token).unwrap()
        };
        let desktop = device("tok-desktop");
        let laptop = device("tok-laptop");

        let stores = EmbeddedAuthority::at(host.state());
        let desktop_writer = Writer::Device("desktop".into());
        let mirror = Mirror::new(&stores, &desktop, host.state(), desktop_writer);
        assert!(mirror.pass(None).failed.is_empty());

        let laptop_state = tempfile::tempdir().unwrap();
        let mut joined = crate::joined::JoinedAuthority::new(
            Arc::new(laptop.clone()),
            laptop_state.path(),
            &[7; 32],
        );
        joined.sync().unwrap();
        assert_eq!(joined.herds().names().unwrap(), ["alpha", "beta"]);
        assert!(joined.ledger().entries().unwrap().contains_key("lh-1"));

        let stop = std::sync::atomic::AtomicBool::new(false);
        let done = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut requests = hosting(&host);
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let failed = requests.pass(&desktop, &remote_desk(&host));
                    assert!(failed.is_empty(), "{failed:?}");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            });
            let follow =
                |herd: &str, cursor: u64| Box::new(laptop.follow(herd, cursor)) as Box<dyn Follow>;
            let tell = Request::Tell {
                member: "lh-1".into(),
                text: "rebase".into(),
            };
            let wait = std::time::Duration::from_secs(20);
            let done = joined.send(&follow, "alpha", "laptop-1", &tell, wait);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            done
        });

        assert_eq!(
            done.unwrap(),
            Done {
                code: 0,
                message: "told lh-1; it's working".into(),
            }
        );
        assert_eq!(
            host.herdr.prompts(),
            [("lh-1".to_string(), "rebase".to_string())]
        );
    }

    #[test]
    fn each_request_body_holds_its_verb_and_arguments_alone() {
        let bodies = [
            Request::Tell {
                member: "lh-1".into(),
                text: "rebase".into(),
            },
            Request::Feed {
                dry_run: false,
                ready_timeout: 60,
            },
            Request::Pause {
                reason: Some("lunch".into()),
            },
            Request::Resume,
            Request::MarkRead,
        ]
        .map(|request| {
            assert_eq!(Request::parse(&request.body()), Ok(request.clone()));
            request.body()
        });
        assert_eq!(
            bodies,
            [
                json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"}),
                json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 60}),
                json!({"kind": "request", "verb": "pause", "reason": "lunch"}),
                json!({"kind": "request", "verb": "resume"}),
                json!({"kind": "request", "verb": "mark_read"}),
            ]
        );
    }
}
