//! What a shepherd's watch reads a phone's messages with (D409): it follows
//! its herds' logs, claims each waiting message through the authority, and
//! hands over a granted one's line to print.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::herd_log::{Followed, HerdLog};
use crate::host_loop::requests::{self, Request, WriteIds};
use crate::joined::{Follows, write_replacing};
use crate::lock::{self, Lock};
use crate::shepherd_mail::{self, Message, State};

/// How long a follow that failed waits before it connects again.
const RECONNECT: Duration = Duration::from_secs(5);
/// How long one try waits for the claim's answer; the runner may be busy with a feed.
const ANSWER_WAIT: Duration = Duration::from_secs(3);
/// How long an unanswered claim waits before it is asked about again.
const RETRY: Duration = Duration::from_secs(2);

/// The authority as this machine's paired device reaches it.
pub struct Connection {
    pub log: Arc<dyn HerdLog>,
    pub follows: Arc<Follows>,
    pub device: String,
}

pub type Connect = dyn Fn() -> Result<Connection> + Send + Sync;

type Waiting = Mutex<BTreeMap<String, Vec<Message>>>;

pub struct Inbox {
    connect: Arc<Connect>,
    /// Where each shepherd's claims not printed yet are kept.
    dir: PathBuf,
    waiting: Arc<Waiting>,
    followed: RefCell<BTreeSet<String>>,
    claims: RefCell<Option<Claims>>,
}

/// One shepherd's claims on this machine.
struct Claims {
    shepherd: String,
    file: PathBuf,
    /// Keeps another watch of this shepherd's here from printing the same claims.
    held: Arc<Lock>,
    unprinted: Vec<Claim>,
    refused: HashSet<(String, u64)>,
    next_try: Option<Instant>,
}

/// A claim sent, kept until its message is printed: sent again under its
/// write ID, the authority answers it as it did the first time.
#[derive(Clone, Serialize, Deserialize)]
struct Claim {
    herd: String,
    message: Message,
    write_id: String,
    #[serde(skip)]
    granted: bool,
}

/// Messages this machine was granted, to print; a later watch prints them
/// again until [`Printed::save`].
pub struct Claimed {
    pub lines: Vec<String>,
    pub printed: Printed,
}

pub struct Printed {
    file: PathBuf,
    left: Vec<Claim>,
    _held: Arc<Lock>,
}

impl Printed {
    pub fn save(&self) -> Result<()> {
        store(&self.file, &self.left)
    }
}

impl Inbox {
    pub fn new(connect: Arc<Connect>, dir: PathBuf) -> Self {
        Inbox {
            connect,
            dir,
            waiting: Arc::default(),
            followed: RefCell::default(),
            claims: RefCell::default(),
        }
    }

    /// Claims for `shepherd` what waits in `herds`, whose files name it;
    /// `None` when nothing new was granted. A message still unanswered is
    /// asked about again on a later call.
    pub fn claim(&self, shepherd: &str, herds: &[String]) -> Result<Option<Claimed>> {
        for herd in herds {
            self.follow(herd);
        }
        let mut claims = self.claims.borrow_mut();
        if claims.is_none() {
            // Most machines serve no authority, so nothing is written until there is something to claim.
            let left = claims_file(&self.dir, shepherd).exists();
            if !left && self.waiting.lock().unwrap().values().all(Vec::is_empty) {
                return Ok(None);
            }
            *claims = Claims::open(&self.dir, shepherd)?;
        }
        let Some(claims) = claims.as_mut() else {
            return Ok(None);
        };
        let new = self.unclaimed(claims, herds);
        let due = claims.next_try.is_none_or(|at| Instant::now() >= at);
        let unanswered = claims.unprinted.iter().any(|c| !c.granted);
        if new.is_empty() && !(due && unanswered) {
            return Ok(None);
        }
        let connection = (self.connect)()?;
        claims.add(new, &connection.device)?;
        claims.ask(&connection, herds)
    }

    fn unclaimed(&self, claims: &Claims, herds: &[String]) -> Vec<(String, Message)> {
        let waiting = self.waiting.lock().unwrap();
        let known = |herd: &str, seq: u64| {
            claims.refused.contains(&(herd.to_string(), seq))
                || (claims.unprinted.iter()).any(|c| c.herd == herd && c.message.seq == seq)
        };
        herds
            .iter()
            .flat_map(|herd| {
                waiting
                    .get(herd)
                    .into_iter()
                    .flatten()
                    .map(move |m| (herd, m))
            })
            .filter(|(herd, m)| !known(herd, m.seq))
            .map(|(herd, m)| (herd.clone(), m.clone()))
            .collect()
    }

    /// Keeps `herd`'s waiting messages up to date from its own thread, since a follow blocks.
    fn follow(&self, herd: &str) {
        if !self.followed.borrow_mut().insert(herd.to_string()) {
            return;
        }
        let (connect, herd) = (self.connect.clone(), herd.to_string());
        let waiting = Arc::downgrade(&self.waiting);
        std::thread::spawn(move || {
            while waiting.strong_count() > 0 {
                // No authority up to follow is the usual state of a machine that serves none.
                let _ = follow_once(&connect, &herd, &waiting);
                std::thread::sleep(RECONNECT);
            }
        });
    }
}

/// Follows `herd` until the follow fails or the inbox is gone.
fn follow_once(connect: &Arc<Connect>, herd: &str, waiting: &Weak<Waiting>) -> Result<()> {
    let connection = connect()?;
    let mut snapshot = connection.log.snapshot(herd)?;
    let mut kept = shepherd_mail::taken(&mut snapshot.state);
    let mut follow = (connection.follows)(herd, snapshot.cursor);
    while let Some(inbox) = waiting.upgrade() {
        let mut messages = shepherd_mail::messages(&kept);
        messages.retain(|m| m.state == State::Waiting);
        inbox.lock().unwrap().insert(herd.to_string(), messages);
        drop(inbox);
        match follow.next()? {
            Followed::Event(event) => shepherd_mail::fold(&mut kept, &event),
            Followed::CaughtUp(_) => {}
            Followed::Restarted(mut snapshot) => {
                kept = shepherd_mail::taken(&mut snapshot.state);
            }
        }
    }
    Ok(())
}

impl Claims {
    /// `None` while another watch of `shepherd`'s on this machine holds them.
    fn open(dir: &Path, shepherd: &str) -> Result<Option<Claims>> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join(format!("{shepherd}.lock"));
        let file = lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        let taken = Lock::try_take(file).with_context(|| format!("lock {}", path.display()))?;
        let Some(held) = taken else {
            return Ok(None);
        };
        let file = claims_file(dir, shepherd);
        let unprinted = match std::fs::read_to_string(&file) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("read {}", file.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
        };
        Ok(Some(Claims {
            shepherd: shepherd.to_string(),
            file,
            held: Arc::new(held),
            unprinted,
            refused: HashSet::new(),
            next_try: None,
        }))
    }

    /// Keeps a claim of each of `new` before any is sent, so one granted to a watch that ends first is still printed.
    fn add(&mut self, new: Vec<(String, Message)>, device: &str) -> Result<()> {
        if new.is_empty() {
            return Ok(());
        }
        let mut ids = WriteIds::new(device);
        self.unprinted
            .extend(new.into_iter().map(|(herd, message)| Claim {
                herd,
                message,
                write_id: ids.next_id(),
                granted: false,
            }));
        store(&self.file, &self.unprinted)
    }

    /// Asks for each claim not granted yet, returning the ones granted now,
    /// each after what came before it in the thread of `herds`, the shepherd's.
    fn ask(&mut self, connection: &Connection, herds: &[String]) -> Result<Option<Claimed>> {
        let mut granted = vec![];
        let mut dropped = vec![];
        let mut failed = None;
        for claim in self.unprinted.iter_mut().filter(|c| !c.granted) {
            let request = Request::ShepherdClaim {
                message: claim.message.seq,
                shepherd: self.shepherd.clone(),
            };
            let answer = requests::send(
                &*connection.log,
                &*connection.follows,
                &claim.herd,
                &claim.write_id,
                &request,
                None,
                ANSWER_WAIT,
            );
            match answer {
                Ok(done) if done.code == 0 => {
                    claim.granted = true;
                    granted.push((claim.herd.clone(), claim.message.clone()));
                }
                Ok(_) => dropped.push((claim.herd.clone(), claim.message.seq)),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        self.next_try = Some(Instant::now() + RETRY);
        if !dropped.is_empty() {
            self.unprinted
                .retain(|c| !dropped.contains(&(c.herd.clone(), c.message.seq)));
            self.refused.extend(dropped);
            store(&self.file, &self.unprinted)?;
        }
        if granted.is_empty() {
            return failed.map_or(Ok(None), Err);
        }
        let states = thread(connection, herds);
        let lines = granted
            .iter()
            .flat_map(|(herd, message)| {
                let mut lines = shepherd_mail::earlier(&states, herd, message);
                lines.push(shepherd_mail::line(herd, message));
                lines
            })
            .collect();
        let left = self.unprinted.iter().filter(|c| !c.granted);
        let printed = Printed {
            file: self.file.clone(),
            left: left.cloned().collect(),
            _held: self.held.clone(),
        };
        Ok(Some(Claimed { lines, printed }))
    }
}

/// What each of `herds` keeps of its shepherd's thread. One that can't be
/// read is left out: a granted message is printed even without what came before it.
fn thread(connection: &Connection, herds: &[String]) -> Vec<(String, Value)> {
    let kept = |herd: &String| {
        let mut snapshot = connection.log.snapshot(herd).ok()?;
        Some((herd.clone(), shepherd_mail::taken(&mut snapshot.state)))
    };
    herds.iter().filter_map(kept).collect()
}

fn claims_file(dir: &Path, shepherd: &str) -> PathBuf {
    dir.join(format!("{shepherd}.json"))
}

fn store(file: &Path, claims: &[Claim]) -> Result<()> {
    write_replacing(file, &serde_json::to_string(claims)?)
}

/// An authority in this process, whose runner answers claims while a test's closure runs.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herd::Paths;
    use crate::herd_log::{Appended, Event, Follow, InProcessLog, LogError, Snapshot};
    use crate::herdr::fake::FakeHerdr;
    use crate::host_loop::requests::{People, Requests, Writer};

    /// Herds `alpha` and `delta` are the default shepherd's, `beta` is
    /// `shepherd-caelum`'s, all kept by olive, and `gamma` is the default's, kept by bob.
    pub(crate) struct Served {
        pub dir: TempDir,
        pub paths: Paths,
        pub log: Arc<InProcessLog>,
    }

    impl Served {
        pub fn new() -> Served {
            let dir = TempDir::new().unwrap();
            let authority = EmbeddedAuthority::at(dir.path());
            let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
            let people = json!({"people": [
                {"id": "p-olive", "name": "olive", "role": "owner"},
                {"id": "p-bob", "name": "bob", "role": "operator"},
            ]});
            std::fs::create_dir_all(dir.path().join("authority")).unwrap();
            let devices = dir.path().join("authority/devices.json");
            std::fs::write(devices, people.to_string()).unwrap();
            for (herd, keys) in [
                ("alpha", ""),
                ("beta", "shepherd = \"caelum\"\n"),
                ("gamma", "keeper = \"bob\"\n"),
                ("delta", ""),
            ] {
                let definition = format!("{keys}repo = {:?}\n", dir.path().to_str().unwrap());
                authority
                    .herds()
                    .create(herd, &definition, &[], &|| Ok(()))
                    .unwrap();
                let body = json!({"kind": "herd.defined", "definition": definition, "prompts": {}});
                log.append(herd, "authority:adopt-1", body).unwrap();
            }
            let paths = Paths::under(dir.path());
            Served { dir, paths, log }
        }

        /// Has olive's phone send `text` to `herd`'s shepherd; returns its `seq` once it waits.
        pub fn sent(&self, herd: &str, text: &str) -> u64 {
            let seq = self.log.snapshot(herd).unwrap().cursor + 1;
            let body = json!({
                "kind": shepherd_mail::SENT, "from": "olive", "at": "2026-12-21T10:00:00Z",
                "about": null, "text": text,
            });
            let id = format!("authority:shepherd-message-{seq}");
            self.log.append(herd, &id, body).unwrap();
            seq
        }

        pub fn message(&self, herd: &str, seq: u64) -> Message {
            let state = self.log.snapshot(herd).unwrap().state;
            let mut messages = shepherd_mail::messages(&state).into_iter();
            messages.find(|m| m.seq == seq).unwrap()
        }

        pub fn follows(&self) -> Arc<Follows> {
            let log = self.log.clone();
            Arc::new(move |herd: &str, cursor: u64| {
                Box::new(Polling {
                    log: log.clone(),
                    herd: herd.to_string(),
                    cursor,
                }) as Box<dyn Follow>
            })
        }

        /// The inbox of olive's `device`, whose claims are kept in a folder of its own.
        pub fn inbox(&self, device: &str) -> Inbox {
            let log: Arc<dyn HerdLog> = Arc::new(Stamped {
                log: self.log.clone(),
                actor: json!({"person": "p-olive", "device": device, "role": "owner"}),
            });
            let (follows, device) = (self.follows(), device.to_string());
            let dir = self.dir.path().join("claims").join(&device);
            let connect = move || {
                Ok(Connection {
                    log: log.clone(),
                    follows: follows.clone(),
                    device: device.clone(),
                })
            };
            Inbox::new(Arc::new(connect), dir)
        }

        /// Runs `body` while the herd's host answers requests.
        pub fn answering<T>(&self, body: impl FnOnce() -> T) -> T {
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let stop = AtomicBool::new(false);
            let herdr = FakeHerdr::new(&[]);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut requests = Requests::new(Writer::Authority, None);
                    while !stop.load(Ordering::SeqCst) {
                        let stores = EmbeddedAuthority::at(self.dir.path());
                        let desk =
                            crate::test_fakes::desk(stores, &self.paths, &herdr, People::Local);
                        assert_eq!(requests.pass(&*self.log, &desk), Vec::<String>::new());
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                let _stop = Stop(&stop);
                body()
            })
        }
    }

    /// Stamps each request with `actor`, as `serve` does from the token.
    struct Stamped {
        log: Arc<InProcessLog>,
        actor: Value,
    }

    impl HerdLog for Stamped {
        fn append(&self, herd: &str, id: &str, mut body: Value) -> Result<Appended, LogError> {
            body["actor"] = self.actor.clone();
            self.log.append(herd, id, body)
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

    struct Polling {
        log: Arc<InProcessLog>,
        herd: String,
        cursor: u64,
    }

    impl Follow for Polling {
        fn next(&mut self) -> Result<Followed, LogError> {
            let next = self
                .log
                .read_after(&self.herd, self.cursor)?
                .into_iter()
                .next();
            Ok(match next {
                Some(event) => {
                    self.cursor = event.seq;
                    Followed::Event(event)
                }
                None => {
                    std::thread::sleep(Duration::from_millis(5));
                    Followed::CaughtUp(self.cursor)
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Served;
    use super::*;

    /// What `inbox` claims for `shepherd` within a quarter second, printed or not.
    fn claimed(inbox: &Inbox, shepherd: &str, herds: &[&str], print: bool) -> Vec<String> {
        let herds: Vec<String> = herds.iter().map(|h| h.to_string()).collect();
        let until = Instant::now() + Duration::from_millis(250);
        let mut lines = vec![];
        while Instant::now() < until {
            if let Some(claimed) = inbox.claim(shepherd, &herds).unwrap() {
                lines.extend(claimed.lines);
                if print {
                    claimed.printed.save().unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        lines
    }

    fn line(herd: &str, seq: u64, text: &str) -> String {
        format!(
            "phone message {herd}/{seq} from olive, sent 2026-12-21 10:00 UTC: {text}\n    \
             reply with: loopherd shepherd reply {herd}/{seq} \"<text>\""
        )
    }

    #[test]
    fn two_machines_watching_one_message_print_it_once_and_the_fold_names_which() {
        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        let (desk, laptop) = (served.inbox("desk"), served.inbox("laptop"));

        let (at_desk, at_laptop) = served.answering(|| {
            std::thread::scope(|scope| {
                let at_desk = scope.spawn(move || claimed(&desk, "shepherd", &["alpha"], true));
                let at_laptop = claimed(&laptop, "shepherd", &["alpha"], true);
                (at_desk.join().unwrap(), at_laptop)
            })
        });

        let printed = [at_desk.clone(), at_laptop].concat();
        assert_eq!(printed, [line("alpha", seq, "feed it")]);
        let host = if at_desk.is_empty() { "laptop" } else { "desk" };
        let read = State::Read { host: host.into() };
        assert_eq!(served.message("alpha", seq).state, read);
    }

    #[test]
    fn a_message_granted_to_a_watch_that_ended_before_printing_it_is_printed_by_the_next_once() {
        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        served.answering(|| {
            let lost = claimed(&served.inbox("desk"), "shepherd", &["alpha"], false);
            assert_eq!(lost, [line("alpha", seq, "feed it")]);
            let next = claimed(&served.inbox("desk"), "shepherd", &["alpha"], true);
            assert_eq!(next, [line("alpha", seq, "feed it")]);
            let later = claimed(&served.inbox("desk"), "shepherd", &["alpha"], true);
            assert_eq!(later, Vec::<String>::new());
        });
    }

    #[test]
    fn a_message_prints_after_what_was_said_before_it_in_any_of_the_shepherds_herds() {
        let served = Served::new();
        served.answering(|| {
            let desk = served.inbox("desk");
            let first = served.sent("alpha", "feed it");
            assert_eq!(
                claimed(&desk, "shepherd", &["alpha", "delta"], true).len(),
                1
            );
            let reply = serde_json::json!({
                "kind": shepherd_mail::REPLIED, "message": first, "from": "shepherd",
                "host": "desk", "at": "2026-12-21T10:00:00Z", "text": "fed",
            });
            let id = "authority:shepherd-replied-1";
            served.log.append("alpha", id, reply).unwrap();
            let next = served.sent("delta", "and delta?");
            assert_eq!(
                claimed(&desk, "shepherd", &["alpha", "delta"], true),
                [
                    "earlier in this phone thread, for context:".to_string(),
                    "    olive, 2026-12-21 10:00 UTC: feed it".into(),
                    format!("    shepherd, 2026-12-21 10:00 UTC, replying to alpha/{first}: fed"),
                    line("delta", next, "and delta?"),
                ]
            );
        });
    }

    #[test]
    fn a_second_watch_of_one_shepherd_on_a_machine_claims_nothing_while_the_first_runs() {
        let served = Served::new();
        served.sent("alpha", "feed it");
        served.answering(|| {
            let first = served.inbox("desk");
            assert_eq!(claimed(&first, "shepherd", &["alpha"], false).len(), 1);
            let second = claimed(&served.inbox("desk"), "shepherd", &["alpha"], true);
            assert_eq!(second, Vec::<String>::new());
        });
    }

    #[test]
    fn a_herd_someone_else_keeps_or_another_shepherds_gives_no_line() {
        let served = Served::new();
        let (beta, gamma) = (served.sent("beta", "one"), served.sent("gamma", "two"));
        served.answering(|| {
            let lines = claimed(&served.inbox("desk"), "shepherd", &["beta", "gamma"], true);
            assert_eq!(lines, Vec::<String>::new());
        });
        assert_eq!(served.message("beta", beta).state, State::Waiting);
        assert_eq!(served.message("gamma", gamma).state, State::Waiting);
    }

    #[test]
    fn nothing_is_written_here_while_no_message_waits() {
        let served = Served::new();
        assert!(claimed(&served.inbox("desk"), "shepherd", &["alpha"], true).is_empty());
        assert!(!served.dir.path().join("claims").exists());
    }
}
