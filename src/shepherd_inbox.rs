//! What a shepherd's watch reads a phone's messages with (D409): it follows
//! its herds' logs, claims each waiting message through the authority, and
//! hands over a granted one's line to print.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::herd_log::{Appended, Followed, HerdLog, LogError};
use crate::host_loop::requests::{self, Request, Unanswered, WriteIds};
use crate::joined::{Follows, keeper_in_file, shepherd_in_file, write_replacing};
use crate::keeper::{Following, Roster};
use crate::lock::{self, Lock};
use crate::shepherd_mail::{self, Message, State, Thread};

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
    /// Asks for the authority's people and which of them this device's is.
    pub people: Arc<People>,
}

pub type People = dyn Fn() -> Result<Roster> + Send + Sync;
pub type Connect = dyn Fn() -> Result<Connection> + Send + Sync;

/// What the follows found, as each keeps it up to date.
#[derive(Default)]
struct Found {
    messages: BTreeMap<String, Vec<Message>>,
    /// The herds read at least once, or whose read failed.
    tried: BTreeSet<String>,
}

type Waiting = Mutex<Found>;

/// Whether a watch hears of its shepherd's messages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Listening {
    /// A herd it reads is known to be shared, so messages can come.
    pub shared: bool,
    /// Which herds are shared, or what waits in one, is still being asked.
    pub asking: bool,
}

impl Listening {
    pub const NO: Listening = Listening::of(false, false);
    /// Each shared herd was read once, or couldn't be.
    pub const YES: Listening = Listening::of(true, false);
    pub const STARTING: Listening = Listening::of(true, true);
    /// Nobody said yet whether a herd is shared.
    pub const UNTOLD: Listening = Listening::of(false, true);

    const fn of(shared: bool, asking: bool) -> Listening {
        Listening { shared, asking }
    }

    /// Of both this one's herds and `other`'s.
    pub fn and(self, other: Listening) -> Listening {
        Listening::of(self.shared || other.shared, self.asking || other.asking)
    }

    /// Once the asking is over, whatever came of it.
    pub fn asked(self) -> Listening {
        Listening::of(self.shared, false)
    }
}

/// Whether a herd's log is asked for at an authority.
pub type Asks = dyn Fn(&str) -> bool + Send + Sync;
/// Whether a herd may be sent messages, before any that wait in it were read.
pub type Shares = dyn Fn(&str) -> Listening + Send + Sync;

/// Where messages are claimed, and for which herds.
#[derive(Clone)]
pub struct Route {
    pub connect: Arc<Connect>,
    /// Where each shepherd's claims not printed yet are kept, a folder for each authority.
    pub dir: PathBuf,
    /// The others aren't asked for, not even by name.
    pub asks: Arc<Asks>,
    /// Whether a herd is on an authority, whose page may send it messages.
    pub shares: Arc<Shares>,
    /// Whether the herds are followed ones, which this machine's `config.toml`
    /// may give another shepherd than their files name. The machine publishing
    /// one knows only its file, so its messages are claimed by that name.
    pub followed: bool,
    /// Another folder of the same authority's claims, which no watch uses now:
    /// what is left there is taken over.
    pub left: Option<PathBuf>,
}

/// Where to claim now; `None` while that can't be told.
type Routes = dyn Fn() -> Result<Option<Route>> + Send;

pub struct Inbox {
    /// Asked at each claim, as a machine may share its first herd while its watch runs.
    route: Box<Routes>,
    at: RefCell<Option<Desk>>,
    listening: Cell<Listening>,
}

/// What an inbox holds of one authority's messages.
struct Desk {
    route: Route,
    waiting: Arc<Waiting>,
    followed: BTreeSet<String>,
    claims: Option<Claims>,
}

/// One shepherd's claims on this machine.
struct Claims {
    shepherd: String,
    file: PathBuf,
    /// Keeps another watch of this shepherd's here from printing the same claims.
    held: Arc<Lock>,
    unprinted: Arc<Mutex<Vec<Claim>>>,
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
    /// The `seq`s of the requests it was sent as before, each compacted away
    /// unheard; one may still be granted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<u64>,
    #[serde(skip)]
    granted: bool,
    /// Printed and so left out of the file, but still known here, since its
    /// herd's follow may be behind and have it waiting.
    #[serde(skip)]
    printed: bool,
}

/// Messages this machine was granted, to print; a later watch prints them
/// again until [`Printed::save`].
pub struct Claimed {
    pub lines: Vec<String>,
    pub printed: Printed,
}

pub struct Printed {
    file: PathBuf,
    /// The shepherd's claims as they are when saved: one may be sent anew
    /// after these messages were granted.
    unprinted: Arc<Mutex<Vec<Claim>>>,
    messages: Vec<(String, u64)>,
    _held: Arc<Lock>,
}

impl Printed {
    pub fn save(&self) -> Result<()> {
        let mut unprinted = self.unprinted.lock().unwrap();
        for claim in unprinted.iter_mut() {
            claim.printed |= self.messages.contains(&claim.key());
        }
        store(&self.file, &unprinted)
    }
}

impl Inbox {
    #[cfg(test)]
    pub fn new(connect: Arc<Connect>, dir: PathBuf) -> Self {
        let asks: Arc<Asks> = Arc::new(|_: &str| true);
        let route = Route {
            connect,
            dir,
            asks,
            shares: Arc::new(|_: &str| Listening::STARTING),
            followed: false,
            left: None,
        };
        Inbox::routed(move || Ok(Some(route.clone())))
    }

    /// An inbox that goes where `route` says when it claims, and claims
    /// nothing while that is nowhere.
    pub fn routed(route: impl Fn() -> Result<Option<Route>> + Send + 'static) -> Self {
        Inbox {
            route: Box::new(route),
            at: RefCell::default(),
            listening: Cell::default(),
        }
    }

    /// Claims for `shepherd` what waits in `herds`, whose files name it;
    /// `None` when nothing new was granted. A message still unanswered is
    /// asked about again on a later call.
    pub fn claim(&self, shepherd: &str, herds: &[String]) -> Result<Option<Claimed>> {
        self.listening.set(Listening::NO);
        let Some(route) = (self.route)()? else {
            return Ok(None);
        };
        let mut at = self.at.borrow_mut();
        // Dropping the desk before ends its follows, so none goes on at the new authority.
        let kept = at.take().filter(|desk| desk.route.dir == route.dir);
        let desk = at.insert(match kept {
            Some(desk) => Desk { route, ..desk },
            None => Desk::new(route),
        });
        // Told before it claims, so a message read meanwhile isn't taken for one it looked at.
        self.listening.set(desk.listening(herds));
        desk.claim(shepherd, herds)
    }

    /// What [`Inbox::listening`] would be after another claim of every herd claimed so far.
    #[cfg(test)]
    pub fn hears(&self) -> Listening {
        let at = self.at.borrow();
        let desk = at.as_ref().expect("claimed before");
        desk.listening(&desk.followed.iter().cloned().collect::<Vec<_>>())
    }

    /// Whether the last [`Inbox::claim`] had every message that waited in its herds to look at.
    pub fn listening(&self) -> Listening {
        self.listening.get()
    }
}

impl Desk {
    fn new(route: Route) -> Desk {
        Desk {
            route,
            waiting: Arc::default(),
            followed: BTreeSet::new(),
            claims: None,
        }
    }

    fn listening(&self, herds: &[String]) -> Listening {
        let found = self.waiting.lock().unwrap();
        let of = |herd: &String| match (self.route.shares)(herd) {
            shared if found.tried.contains(herd) => shared.asked(),
            shared => shared,
        };
        herds.iter().map(of).fold(Listening::NO, Listening::and)
    }

    fn claim(&mut self, shepherd: &str, herds: &[String]) -> Result<Option<Claimed>> {
        let asks = self.route.asks.clone();
        let herds: Vec<String> = herds.iter().filter(|h| asks(h)).cloned().collect();
        for herd in &herds {
            self.follow(herd);
        }
        if self.claims.is_none() {
            // Most machines serve no authority, so nothing is written until there is something to claim.
            let kept = |dir: &PathBuf| claims_file(dir, shepherd).exists();
            let left = kept(&self.route.dir) || self.route.left.as_ref().is_some_and(kept);
            if !left && (self.waiting.lock().unwrap().messages.values()).all(Vec::is_empty) {
                return Ok(None);
            }
            self.claims = Claims::open(&self.route.dir, shepherd)?;
        }
        if let (Some(claims), Some(left)) = (&mut self.claims, &self.route.left) {
            claims.take_over(left)?;
        }
        let Some(claims) = &self.claims else {
            return Ok(None);
        };
        let new = self.unclaimed(claims, &herds);
        let due = claims.next_try.is_none_or(|at| Instant::now() >= at);
        let unanswered =
            (claims.unprinted.lock().unwrap().iter()).any(|c| !c.granted && asks(&c.herd));
        if new.is_empty() && !(due && unanswered) {
            return Ok(None);
        }
        let connection = (self.route.connect)()?;
        let Some(claims) = &mut self.claims else {
            return Ok(None);
        };
        claims.add(new, &connection.device)?;
        claims.ask(&connection, &herds, &*asks, self.route.followed)
    }

    fn unclaimed(&self, claims: &Claims, herds: &[String]) -> Vec<(String, Message)> {
        let found = self.waiting.lock().unwrap();
        let unprinted = claims.unprinted.lock().unwrap();
        let known = |herd: &str, seq: u64| {
            claims.refused.contains(&(herd.to_string(), seq))
                || (unprinted.iter()).any(|c| c.herd == herd && c.message.seq == seq)
        };
        herds
            .iter()
            .flat_map(|herd| {
                found
                    .messages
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
    fn follow(&mut self, herd: &str) {
        if !self.followed.insert(herd.to_string()) {
            return;
        }
        let Route { connect, asks, .. } = self.route.clone();
        let herd = herd.to_string();
        let waiting = Arc::downgrade(&self.waiting);
        std::thread::spawn(move || {
            while waiting.strong_count() > 0 {
                // It may have been taken off the shared herds since the last connection.
                if asks(&herd) {
                    // No authority up to follow is the usual state of a machine that serves none.
                    let _ = follow_once(&connect, &herd, &waiting);
                    if let Some(found) = waiting.upgrade() {
                        found.lock().unwrap().tried.insert(herd.clone());
                    }
                }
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
        let mut found = inbox.lock().unwrap();
        found.messages.insert(herd.to_string(), messages);
        found.tried.insert(herd.to_string());
        drop(found);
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
        let unprinted = kept_in(&file)?;
        Ok(Some(Claims {
            shepherd: shepherd.to_string(),
            file,
            held: Arc::new(held),
            unprinted: Arc::new(Mutex::new(unprinted)),
            refused: HashSet::new(),
            next_try: None,
        }))
    }

    /// Moves here the claims an earlier watch left in the folder `left`. One
    /// that another watch still holds there is left to it.
    fn take_over(&mut self, left: &Path) -> Result<()> {
        let file = claims_file(left, &self.shepherd);
        if !file.exists() {
            return Ok(());
        }
        let Some(held) = Claims::open(left, &self.shepherd)? else {
            return Ok(());
        };
        let mut unprinted = self.unprinted.lock().unwrap();
        for claim in std::mem::take(&mut *held.unprinted.lock().unwrap()) {
            if !unprinted.iter().any(|c| c.key() == claim.key()) {
                unprinted.push(claim);
            }
        }
        store(&self.file, &unprinted)?;
        std::fs::remove_file(&file).with_context(|| format!("remove {}", file.display()))
    }

    /// Keeps a claim of each of `new` before any is sent, so one granted to a watch that ends first is still printed.
    fn add(&mut self, new: Vec<(String, Message)>, device: &str) -> Result<()> {
        if new.is_empty() {
            return Ok(());
        }
        let mut ids = WriteIds::new(device);
        let new = new.into_iter().map(|(herd, message)| Claim {
            herd,
            message,
            write_id: ids.next_id(),
            earlier: vec![],
            granted: false,
            printed: false,
        });
        // Ahead of the ones already asked about in vain, so those can't hold these up.
        let mut unprinted = self.unprinted.lock().unwrap();
        unprinted.splice(0..0, new);
        store(&self.file, &unprinted)
    }

    /// Asks for each claim not granted yet, returning the ones granted now in
    /// the order they were sent, each after what came before it in the thread
    /// of `herds`, the shepherd's. A claim that can't be settled ends the
    /// round, which waits out only one answer, and goes last in the next. One
    /// of a herd `asks` leaves out stays as it is. A `followed` herd's goes
    /// under the shepherd its file names, as [`Route::followed`] says.
    fn ask(
        &mut self,
        connection: &Connection,
        herds: &[String],
        asks: &Asks,
        followed: bool,
    ) -> Result<Option<Claimed>> {
        let mut granted = vec![];
        let mut dropped = vec![];
        let mut unsettled = None;
        let mut unprinted = self.unprinted.lock().unwrap();
        let asked = |c: &&mut Claim| !c.granted && asks(&c.herd);
        for claim in unprinted.iter_mut().filter(asked) {
            let shepherd = match followed {
                false => Ok(self.shepherd.clone()),
                true => (connection.log.snapshot(&claim.herd))
                    .map(|on| shepherd_in_file(&on.state["herd"]["definition"])),
            };
            let shepherd = match shepherd {
                Ok(shepherd) => shepherd,
                Err(e) => {
                    unsettled = Some((claim.key(), e.into()));
                    break;
                }
            };
            let request = Request::ShepherdClaim {
                message: claim.message.seq,
                shepherd,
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
            let ours = match answer {
                Ok(done) if done.code == 0 => Ok(true),
                Ok(_) if claim.earlier.is_empty() => Ok(false),
                Ok(_) => (connection.log.snapshot(&claim.herd))
                    .map(|snapshot| claim.granted_in(&snapshot.state, None))
                    .map_err(Into::into),
                Err(e) if e.is::<Unanswered>() => claim.settle(connection, &request, e),
                Err(e) => Err(e),
            };
            match ours {
                Ok(true) => {
                    claim.granted = true;
                    granted.push((claim.herd.clone(), claim.message.clone()));
                }
                Ok(false) => dropped.push(claim.key()),
                Err(e) => {
                    unsettled = Some((claim.key(), e));
                    break;
                }
            }
        }
        self.next_try = Some(Instant::now() + RETRY);
        let changed = !dropped.is_empty() || unsettled.is_some();
        unprinted.retain(|c| !dropped.contains(&c.key()));
        self.refused.extend(dropped);
        let failed = unsettled.map(|(key, e)| {
            unprinted.sort_by_key(|c| c.key() == key);
            e
        });
        let stored = match changed {
            true => store(&self.file, &unprinted),
            false => Ok(()),
        };
        granted.sort_by(|(a_herd, a), (b_herd, b)| {
            (&a.at, a_herd, a.seq).cmp(&(&b.at, b_herd, b.seq))
        });
        // A failed write mustn't lose the lines granted; saving them as printed writes again.
        if granted.is_empty() {
            stored?;
            return failed.map_or(Ok(None), Err);
        }
        let states = folds(connection, herds, &granted);
        let thread = Thread::of(&states);
        let lines = granted
            .iter()
            .flat_map(|(herd, message)| {
                let mut lines = thread.before(herd, message);
                lines.push(shepherd_mail::line(herd, message));
                lines
            })
            .collect();
        let granted = unprinted.iter().filter(|c| c.granted);
        let printed = Printed {
            file: self.file.clone(),
            messages: granted.map(Claim::key).collect(),
            unprinted: self.unprinted.clone(),
            _held: self.held.clone(),
        };
        Ok(Some(Claimed { lines, printed }))
    }
}

impl Claim {
    fn key(&self) -> (String, u64) {
        (self.herd.clone(), self.message.seq)
    }

    /// Whether this claim, sent as `request` and left `unanswered`, was
    /// granted, as its herd's snapshot tells. Fails with `unanswered` while
    /// the answer may still come. A claim whose answer compaction may have
    /// dropped while its message still waits is sent anew from now on: the
    /// host answers in order, so once it answers that one it has run this one
    /// or never will.
    fn settle(
        &mut self,
        connection: &Connection,
        request: &Request,
        unanswered: anyhow::Error,
    ) -> Result<bool> {
        let log = &*connection.log;
        let (Appended::New(seq) | Appended::Duplicate(seq)) =
            log.append(&self.herd, &self.write_id, request.body())?;
        // Whether the request itself is gone, which its host may never have run.
        // Read before the snapshot, which then holds whatever a dropped answer granted.
        let compacted = matches!(
            log.read_after(&self.herd, seq.saturating_sub(1)),
            Err(LogError::CursorCompacted { .. })
        );
        let state = log.snapshot(&self.herd)?.state;
        if self.granted_in(&state, Some(seq)) {
            return Ok(true);
        }
        if !compacted {
            return Err(unanswered);
        }
        let mut messages = shepherd_mail::messages(&state).into_iter();
        if messages.any(|m| m.seq == self.message.seq && m.state == State::Waiting) {
            self.earlier.push(seq);
            self.write_id = WriteIds::new(&connection.device).next_id();
            return Err(unanswered);
        }
        Ok(false)
    }

    /// Whether `state`, its herd's fold, has its message granted to the
    /// request it was sent as at `latest`, or to one of those before.
    fn granted_in(&self, state: &Value, latest: Option<u64>) -> bool {
        let granted = shepherd_mail::granted_claim(state, self.message.seq);
        granted.is_some_and(|by| latest == Some(by) || self.earlier.contains(&by))
    }
}

/// What each of `herds` keeps of the thread the `granted` messages are in:
/// that of the one person this device is of, who keeps the herds of those
/// messages, or none would be granted. Another herd someone else keeps is left
/// out, as is one whose keeper can't be told or that can't be read: a granted
/// message is printed even without what came before it.
fn folds(
    connection: &Connection,
    herds: &[String],
    granted: &[(String, Message)],
) -> Vec<(String, Value)> {
    let ours = |herd: &String| granted.iter().any(|(of, _)| of == herd);
    let alone = herds.iter().all(ours);
    let roster = (!alone).then(|| (connection.people)().ok()).flatten();
    let listing = (!alone).then(|| connection.log.listing().ok()).flatten();
    let keepers = Following {
        roster: roster.as_ref(),
        published_by_you: listing.and_then(|listing| listing.published_by_you),
    };
    let kept = |herd: &String| {
        let mut state = connection.log.snapshot(herd).ok()?.state;
        let setting = keeper_in_file(&state);
        let keeps = ours(herd) || keepers.keeps(herd, setting.as_deref()) == Some(true);
        keeps.then(|| (herd.clone(), shepherd_mail::taken(&mut state)))
    };
    herds.iter().filter_map(kept).collect()
}

fn claims_file(dir: &Path, shepherd: &str) -> PathBuf {
    dir.join(format!("{shepherd}.json"))
}

/// The claims in `file`, none without it.
fn kept_in(file: &Path) -> Result<Vec<Claim>> {
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("read {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("read {}", file.display())),
    }
}

/// Writes the claims not printed yet of `claims` to `file`.
fn store(file: &Path, claims: &[Claim]) -> Result<()> {
    let unprinted: Vec<&Claim> = claims.iter().filter(|c| !c.printed).collect();
    write_replacing(file, &serde_json::to_string(&unprinted)?)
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
    use crate::herd_log::{Event, InProcessLog, Listing, Snapshot};
    use crate::herdr::fake::FakeHerdr;
    use crate::host_loop::requests::{People, Requests, Writer};
    use crate::test_fakes::RemoteAuthority;

    /// Herds `alpha` and `delta` are the default shepherd's, `beta` is
    /// `shepherd-caelum`'s, all kept by olive, and `gamma` is the default's, kept by bob.
    pub(crate) struct Served {
        pub dir: TempDir,
        pub paths: Paths,
        pub log: Arc<InProcessLog>,
        writer: Writer,
        /// Where the people are read when olive's device `desk` hosts the
        /// herds on a cloud authority.
        _people: Option<RemoteAuthority>,
    }

    impl Served {
        pub fn new() -> Served {
            Served::by(Writer::Authority)
        }

        /// The herds as olive's device `desk` publishes them to a cloud authority.
        pub fn on_a_cloud() -> Served {
            Served::by(Writer::Device("desk".into()))
        }

        fn by(writer: Writer) -> Served {
            let dir = TempDir::new().unwrap();
            let authority = EmbeddedAuthority::at(dir.path());
            let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
            let people = people();
            std::fs::create_dir_all(dir.path().join("authority")).unwrap();
            let remote = match writer {
                Writer::Device(_) => Some(RemoteAuthority::hosting(dir.path(), people, "p-olive")),
                Writer::Authority => {
                    let devices = dir.path().join("authority/devices.json");
                    std::fs::write(devices, json!({"people": people}).to_string()).unwrap();
                    None
                }
            };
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
                log.append(herd, &writer.id("adopt-1"), body).unwrap();
            }
            let paths = Paths::under(dir.path());
            Served {
                dir,
                paths,
                log,
                writer,
                _people: remote,
            }
        }

        /// Has olive's phone, or the cloud from her session, send `text` to `herd`'s shepherd; returns its `seq` once it waits.
        pub fn sent(&self, herd: &str, text: &str) -> u64 {
            self.sent_at("2026-12-21T10:00:00Z", herd, text)
        }

        /// [`Served::sent`], at the time `at`.
        pub fn sent_at(&self, at: &str, herd: &str, text: &str) -> u64 {
            let seq = self.log.snapshot(herd).unwrap().cursor + 1;
            let body = json!({
                "kind": shepherd_mail::SENT, "from": "olive", "at": at,
                "about": null, "text": text,
            });
            let id = format!("authority:shepherd-message-{seq}");
            self.log.append(herd, &id, body).unwrap();
            seq
        }

        /// Has `herd`'s message `seq` read on `host`, whoever keeps the herd.
        pub fn read(&self, herd: &str, seq: u64, host: &str) {
            let body = json!({"kind": shepherd_mail::CLAIMED, "message": seq, "host": host});
            let id = format!("authority:shepherd-claimed-{seq}");
            self.log.append(herd, &id, body).unwrap();
        }

        pub fn message(&self, herd: &str, seq: u64) -> Message {
            let state = self.log.snapshot(herd).unwrap().state;
            let mut messages = shepherd_mail::messages(&state).into_iter();
            messages.find(|m| m.seq == seq).unwrap()
        }

        pub fn follows(&self) -> Arc<Follows> {
            let log = self.log.clone();
            Arc::new(move |herd: &str, cursor: u64| {
                crate::test_fakes::restarting_follow(log.clone(), herd, cursor)
            })
        }

        /// [`Served::inbox`] on a machine that shares only the herds `shares` says.
        pub fn inbox_sharing(&self, device: &str, shares: fn(&str) -> Listening) -> Inbox {
            let route = (self.inbox(device).route)().unwrap().unwrap();
            let route = Route {
                asks: Arc::new(move |herd: &str| shares(herd).shared),
                shares: Arc::new(shares),
                ..route
            };
            Inbox::routed(move || Ok(Some(route.clone())))
        }

        /// The inbox of olive's `device`, whose claims are kept in a folder of its own.
        pub fn inbox(&self, device: &str) -> Inbox {
            let log: Arc<dyn HerdLog> = Arc::new(self.stamped(device));
            let (follows, device) = (self.follows(), device.to_string());
            let dir = self.dir.path().join("claims").join(&device);
            let connect = move || {
                Ok(Connection {
                    log: log.clone(),
                    follows: follows.clone(),
                    device: device.clone(),
                    people: Arc::new(|| Ok(Roster::told(people(), "p-olive"))),
                })
            };
            Inbox::new(Arc::new(connect), dir)
        }

        /// The log as olive's `device` writes to it.
        fn stamped(&self, device: &str) -> Stamped {
            Stamped {
                log: self.log.clone(),
                actor: json!({"person": "p-olive", "device": device, "role": "owner"}),
            }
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
                    let mut requests = Requests::new(self.writer.clone(), None);
                    let (log, people): (Arc<dyn HerdLog>, _) = match &self.writer {
                        Writer::Authority => (self.log.clone(), People::Local),
                        Writer::Device(host) => (Arc::new(self.stamped(host)), People::Remote),
                    };
                    while !stop.load(Ordering::SeqCst) {
                        let stores = EmbeddedAuthority::at(self.dir.path());
                        let desk = crate::test_fakes::desk(stores, &self.paths, &herdr, people);
                        assert_eq!(requests.pass(&*log, &desk), Vec::<String>::new());
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                let _stop = Stop(&stop);
                body()
            })
        }
    }

    fn people() -> Value {
        json!([
            {"id": "p-olive", "name": "olive", "role": "owner"},
            {"id": "p-bob", "name": "bob", "role": "operator"},
        ])
    }

    /// Stamps each request and answer with `actor`, as an authority does from the token.
    struct Stamped {
        log: Arc<InProcessLog>,
        actor: Value,
    }

    impl HerdLog for Stamped {
        fn append(&self, herd: &str, id: &str, mut body: Value) -> Result<Appended, LogError> {
            if body["kind"] == "request" || body["kind"] == "request.done" {
                body["actor"] = self.actor.clone();
            }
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
        /// Each herd here is published by olive's machine.
        fn listing(&self) -> Result<Listing, LogError> {
            let listing = self.log.listing()?;
            Ok(Listing {
                published_by_you: Some(listing.herds.iter().cloned().collect()),
                ..listing
            })
        }
        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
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
        for served in [Served::new(), Served::on_a_cloud()] {
            printed_once_by_one_of_two_machines(served);
        }
    }

    fn printed_once_by_one_of_two_machines(served: Served) {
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
    fn a_cloud_herd_kept_by_someone_else_has_its_message_left_waiting() {
        let served = Served::on_a_cloud();
        let seq = served.sent("gamma", "feed it");
        let printed =
            served.answering(|| claimed(&served.inbox("laptop"), "shepherd", &["gamma"], true));
        assert_eq!(printed, Vec::<String>::new());
        assert_eq!(served.message("gamma", seq).state, State::Waiting);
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

    /// What olive's watch, of `followed` herds or her own, prints for a
    /// message to `delta` once alpha's and bob's gamma's were read, from an
    /// authority that says who its people are and who publishes, if it `tells`.
    fn after_bobs(served: &Served, followed: bool, tells: bool) -> Vec<String> {
        for (herd, text, host) in [
            ("alpha", "feed it", "desk"),
            ("gamma", "for bob's shepherd", "bobs"),
        ] {
            let seq = served.sent_at("2026-12-21T09:00:00Z", herd, text);
            served.read(herd, seq, host);
        }
        served.sent("delta", "and delta?");
        let route = (served.inbox("laptop").route)().unwrap().unwrap();
        let connect = route.connect.clone();
        let connect: Arc<Connect> = Arc::new(move || {
            let connection = connect()?;
            if tells {
                return Ok(connection);
            }
            // Leaked, as a test's log outlives the threads that follow it.
            let inner: &'static Arc<dyn HerdLog> = Box::leak(Box::new(connection.log));
            // Its listing leaves out who publishes.
            let log = crate::test_fakes::ToldLog {
                inner: &**inner,
                appended: Box::new(|_, _| {}),
                asked: Box::new(|_| {}),
            };
            Ok(Connection {
                log: Arc::new(log),
                people: Arc::new(|| anyhow::bail!("down")),
                ..connection
            })
        });
        let route = Route {
            connect,
            followed,
            ..route
        };
        let inbox = Inbox::routed(move || Ok(Some(route.clone())));
        let herds = ["alpha", "delta", "gamma"];
        served.answering(|| claimed_until(&inbox, &herds, |lines| !lines.is_empty()))
    }

    fn after_alphas_alone(served: &Served) -> Vec<String> {
        let delta = served.log.snapshot("delta").unwrap().state;
        vec![
            "earlier in this phone thread, for context:".to_string(),
            "    olive, 2026-12-21 09:00 UTC: feed it".into(),
            line(
                "delta",
                shepherd_mail::messages(&delta)[0].seq,
                "and delta?",
            ),
        ]
    }

    #[test]
    fn the_hosts_watch_leaves_a_herd_someone_else_keeps_out_of_the_earlier_lines() {
        let served = Served::new();
        let lines = after_bobs(&served, false, true);
        assert_eq!(lines, after_alphas_alone(&served));
    }

    #[test]
    fn a_joined_machines_watch_leaves_a_herd_someone_else_keeps_out_of_the_earlier_lines() {
        let served = Served::on_a_cloud();
        let lines = after_bobs(&served, true, true);
        assert_eq!(lines, after_alphas_alone(&served));
    }

    #[test]
    fn with_the_keepers_untold_a_message_prints_after_its_own_herds_lines_alone() {
        let served = Served::on_a_cloud();
        let first = served.sent("delta", "delta first");
        served.read("delta", first, "desk");
        let lines = after_bobs(&served, true, false);
        let delta = served.log.snapshot("delta").unwrap().state;
        let second = shepherd_mail::messages(&delta)[1].seq;
        assert_eq!(
            lines,
            [
                "earlier in this phone thread, for context:".to_string(),
                "    olive, 2026-12-21 10:00 UTC: delta first".into(),
                line("delta", second, "and delta?"),
            ]
        );
    }

    #[test]
    fn a_watch_running_when_the_first_herd_is_shared_asks_the_authority_for_that_one_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        let asked: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let shared = Arc::new(AtomicBool::new(false));
        let Route { connect, dir, .. } = (served.inbox("desk").route)().unwrap().unwrap();
        let (table, told) = (shared.clone(), asked.clone());
        let inbox = Inbox::routed(move || {
            let to_serve = !table.load(Ordering::SeqCst);
            let (connect, told) = (connect.clone(), told.clone());
            let connect = move || {
                anyhow::ensure!(!to_serve, "no serve runs here");
                let connection = connect()?;
                let (inner, told) = (connection.log, told.clone());
                // Leaked, as a test's log outlives the threads that follow it.
                let inner: &'static Arc<dyn HerdLog> = Box::leak(Box::new(inner));
                let log = crate::test_fakes::ToldLog {
                    inner: &**inner,
                    appended: Box::new(|_, _| {}),
                    asked: Box::new(move |herd| told.lock().unwrap().extend([herd.to_string()])),
                };
                Ok(Connection {
                    log: Arc::new(log),
                    ..connection
                })
            };
            Ok(Some(Route {
                connect: Arc::new(connect),
                dir: dir.join(if to_serve { "own" } else { "remote" }),
                asks: Arc::new(move |herd: &str| to_serve || herd == "alpha"),
                shares: Arc::new(move |herd: &str| match to_serve || herd == "alpha" {
                    true => Listening::STARTING,
                    false => Listening::NO,
                }),
                followed: false,
                left: None,
            }))
        });
        let herds = ["alpha", "delta"];
        assert_eq!(
            claimed(&inbox, "shepherd", &herds, true),
            Vec::<String>::new()
        );

        shared.store(true, Ordering::SeqCst);
        let lines = served.answering(|| claimed_until(&inbox, &herds, |lines| !lines.is_empty()));

        assert_eq!(lines, [line("alpha", seq, "feed it")]);
        // Past when a follow begun before the share would connect again.
        std::thread::sleep(RECONNECT + Duration::from_millis(500));
        assert_eq!(
            *asked.lock().unwrap(),
            BTreeSet::from(["alpha".to_string()])
        );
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
    fn it_listens_once_what_waits_was_read_or_couldnt_be_and_which_herds_are_shared_is_told() {
        let served = Served::new();
        let after_claims = |inbox: &Inbox, herds: &[&str]| {
            let herds: Vec<String> = herds.iter().map(|h| h.to_string()).collect();
            inbox.claim("shepherd", &herds).unwrap();
            let first = inbox.listening();
            let until = Instant::now() + Duration::from_secs(2);
            while inbox.listening().asking && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
                inbox.claim("shepherd", &herds).unwrap();
            }
            (first, inbox.listening())
        };
        const NO: Listening = Listening::NO;
        const YES: Listening = Listening::YES;
        const STARTING: Listening = Listening::STARTING;
        const UNTOLD: Listening = Listening::UNTOLD;

        let shared = served.inbox_sharing("desk", |herd| match herd {
            "alpha" => STARTING,
            _ => NO,
        });
        assert_eq!(after_claims(&shared, &["alpha", "delta"]), (STARTING, YES));
        assert_eq!(after_claims(&shared, &["delta"]), (NO, NO));
        assert_eq!(after_claims(&shared, &[]), (NO, NO));
        let untold = served.inbox_sharing("desk", |_| UNTOLD);
        assert_eq!(after_claims(&untold, &["alpha"]), (UNTOLD, UNTOLD));
        let down = Inbox::new(
            Arc::new(|| anyhow::bail!("down")),
            served.dir.path().join("claims"),
        );
        assert_eq!(after_claims(&down, &["alpha"]), (STARTING, YES));
    }

    #[test]
    fn nothing_is_written_here_while_no_message_waits() {
        let served = Served::new();
        assert!(claimed(&served.inbox("desk"), "shepherd", &["alpha"], true).is_empty());
        assert!(!served.dir.path().join("claims").exists());
    }

    /// Where `inbox` keeps the default shepherd's claims.
    fn kept_in(inbox: &Inbox) -> PathBuf {
        claims_file(&(inbox.route)().unwrap().unwrap().dir, "shepherd")
    }

    /// Keeps a claim of `alpha`'s `message` as `device`'s watch does once it
    /// has sent it, unanswered; returns its request's `seq`.
    fn sent_unheard(served: &Served, device: &str, message: u64) -> u64 {
        let inbox = served.inbox(device);
        let claim = Claim {
            herd: "alpha".into(),
            message: served.message("alpha", message),
            write_id: format!("{device}-unheard-1"),
            earlier: vec![],
            granted: false,
            printed: false,
        };
        let Route { connect, dir, .. } = (inbox.route)().unwrap().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        store(&claims_file(&dir, "shepherd"), std::slice::from_ref(&claim)).unwrap();
        let request = Request::ShepherdClaim {
            message,
            shepherd: "shepherd".into(),
        };
        let log = connect().unwrap().log;
        log.append("alpha", &claim.write_id, request.body())
            .unwrap();
        served.log.snapshot("alpha").unwrap().cursor
    }

    /// Has the host answer request `seq` of `alpha`'s, then drops the whole log.
    fn answered_and_compacted(served: &Served, seq: u64) {
        served.answering(|| {
            let answers = |e: &crate::herd_log::Event| e.body["request"] == seq;
            let until = Instant::now() + Duration::from_secs(10);
            while !(served.log.read_after("alpha", seq).unwrap().iter()).any(answers) {
                assert!(Instant::now() < until, "request {seq} is never answered");
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let head = served.log.snapshot("alpha").unwrap().cursor;
        served.log.compact("alpha", head).unwrap();
    }

    #[test]
    fn a_followed_herds_message_is_claimed_as_the_shepherd_its_file_names() {
        let served = Served::on_a_cloud();
        let (alpha, beta) = (served.sent("alpha", "one"), served.sent("beta", "two"));
        for followed in [false, true] {
            let route = (served.inbox("laptop").route)().unwrap().unwrap();
            let inbox = Inbox::routed(move || {
                Ok(Some(Route {
                    followed,
                    ..route.clone()
                }))
            });
            // Both given to ann here, by config.toml alone.
            let herds = ["alpha", "beta"];
            let mut lines = served.answering(|| claimed(&inbox, "shepherd-ann", &herds, true));
            // Less what came before in the thread, if they weren't claimed at once.
            lines.retain(|line| line.starts_with("phone message"));
            // Each herd is followed on its own, so either's message may be claimed first.
            lines.sort();
            let expected = [line("alpha", alpha, "one"), line("beta", beta, "two")];
            match followed {
                false => assert_eq!(lines, Vec::<String>::new()),
                true => assert_eq!(lines, expected),
            }
        }
    }

    #[test]
    fn claims_left_in_the_folder_of_another_setting_are_printed_once_no_watch_holds_them() {
        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        let route = (served.inbox("desk").route)().unwrap().unwrap();
        let left = route.dir.join("shared");
        let before = Route {
            dir: left.clone(),
            ..route.clone()
        };
        let before = Inbox::routed(move || Ok(Some(before.clone())));
        // Granted to a watch that ends before it is printed.
        let lines = served.answering(|| claimed(&before, "shepherd", &["alpha"], false));
        assert_eq!(lines, [line("alpha", seq, "feed it")]);
        let now = Route {
            left: Some(left.clone()),
            ..route
        };
        let after = Inbox::routed(move || Ok(Some(now.clone())));

        served.answering(|| {
            assert!(claimed(&after, "shepherd", &["alpha"], true).is_empty());
            drop(before);
            let lines = claimed_until(&after, &["alpha"], |lines| !lines.is_empty());
            assert_eq!(lines, [line("alpha", seq, "feed it")]);
        });
        assert!(!claims_file(&left, "shepherd").exists());
    }

    /// What `inbox` claims of `herds` until `enough` of the lines so far, or
    /// for 20 seconds, whatever fails meanwhile.
    fn claimed_until(
        inbox: &Inbox,
        herds: &[&str],
        enough: impl Fn(&[String]) -> bool,
    ) -> Vec<String> {
        let herds: Vec<String> = herds.iter().map(|h| h.to_string()).collect();
        let until = Instant::now() + Duration::from_secs(20);
        let mut lines = vec![];
        while !enough(&lines) && Instant::now() < until {
            if let Ok(Some(claimed)) = inbox.claim("shepherd", &herds) {
                lines.extend(claimed.lines);
                claimed.printed.save().unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        lines
    }

    /// What `device`'s next watch prints of `alpha` until it keeps no claim.
    fn settled(served: &Served, device: &str) -> Vec<String> {
        let inbox = served.inbox(device);
        let file = kept_in(&inbox);
        let kept = || std::fs::read_to_string(&file).unwrap();
        let lines = claimed_until(&inbox, &["alpha"], |_| kept() == "[]");
        assert_eq!(kept(), "[]", "a claim is still kept");
        lines
    }

    #[test]
    fn a_granted_claim_whose_answer_was_compacted_away_is_printed_once() {
        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        let request = sent_unheard(&served, "desk", seq);
        answered_and_compacted(&served, request);

        served.answering(|| {
            assert_eq!(settled(&served, "desk"), [line("alpha", seq, "feed it")]);
            let later = claimed(&served.inbox("desk"), "shepherd", &["alpha"], true);
            assert_eq!(later, Vec::<String>::new());
        });
    }

    #[test]
    fn a_refused_claim_whose_answer_was_compacted_away_is_dropped_even_if_this_machine_read_it() {
        for reader in ["laptop", "desk"] {
            let served = Served::new();
            let seq = served.sent("alpha", "feed it");
            let first =
                served.answering(|| claimed(&served.inbox(reader), "shepherd", &["alpha"], true));
            assert_eq!(first, [line("alpha", seq, "feed it")]);
            let request = sent_unheard(&served, "desk", seq);
            answered_and_compacted(&served, request);

            let lines = served.answering(|| settled(&served, "desk"));

            assert_eq!(lines, Vec::<String>::new(), "read on {reader}");
        }
    }

    /// Compacts a claim's request away unrun, and `later` events after it;
    /// checks the claim is printed once the host is back.
    fn compacted_unrun(later: u64) {
        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        let request = sent_unheard(&served, "desk", seq);
        for n in 0..later {
            let note = serde_json::json!({"kind": "note"});
            let id = format!("desk-note-{n}");
            served.log.append("alpha", &id, note).unwrap();
        }
        served.log.compact("alpha", request + later).unwrap();

        let lines = served.answering(|| settled(&served, "desk"));

        assert_eq!(lines, [line("alpha", seq, "feed it")]);
    }

    #[test]
    fn a_claim_compacted_away_before_the_host_ran_it_is_sent_anew_and_printed() {
        compacted_unrun(1);
    }

    #[test]
    fn a_claim_that_is_the_last_event_compacted_is_sent_anew_and_printed() {
        compacted_unrun(0);
    }

    #[test]
    fn saving_what_was_printed_keeps_a_claim_sent_anew_since_it_was_granted() {
        let served = Served::new();
        let bobs = serde_json::json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        (served.log.append("omega", "bobs-adopt-1", bobs)).unwrap();
        served.sent("omega", "still waits");
        served.sent("alpha", "feed it");
        let desk = served.inbox("desk");
        let herds = ["alpha".to_string(), "omega".to_string()];
        let until = Instant::now() + Duration::from_secs(20);
        let kept = || -> Vec<Claim> {
            let text = std::fs::read_to_string(kept_in(&desk));
            text.map_or(vec![], |text| serde_json::from_str(&text).unwrap())
        };
        let sent_anew = || kept().into_iter().find(|c| !c.earlier.is_empty());
        let (mut granted, mut compacted) = (None, false);
        served.answering(|| {
            while sent_anew().is_none() {
                assert!(Instant::now() < until, "no claim is sent anew");
                if let Ok(Some(claimed)) = desk.claim("shepherd", &herds) {
                    granted = Some(claimed);
                }
                let asked = kept().len() == 2;
                if granted.is_some() && asked && !compacted {
                    let head = served.log.snapshot("omega").unwrap().cursor;
                    served.log.compact("omega", head).unwrap();
                    compacted = true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let anew = sent_anew().unwrap();

        granted.unwrap().printed.save().unwrap();

        let left: Vec<_> = kept()
            .into_iter()
            .map(|c| (c.herd, c.write_id, c.earlier))
            .collect();
        assert_eq!(left, [(anew.herd, anew.write_id, anew.earlier)]);
    }

    #[test]
    fn a_claim_sent_anew_is_printed_when_the_first_was_granted_after_all() {
        let served = Served::new();
        let seq = served.sent("alpha", "feed it");
        let request = sent_unheard(&served, "desk", seq);
        answered_and_compacted(&served, request);
        let file = kept_in(&served.inbox("desk"));
        let kept = std::fs::read_to_string(&file).unwrap();
        let mut kept: Vec<Claim> = serde_json::from_str(&kept).unwrap();
        kept[0].earlier = vec![request];
        kept[0].write_id = "desk-anew-1".into();
        store(&file, &kept).unwrap();

        let lines = served.answering(|| settled(&served, "desk"));

        assert_eq!(lines, [line("alpha", seq, "feed it")]);
    }

    #[test]
    fn a_claim_no_host_answers_holds_up_none_behind_it() {
        let served = Served::new();
        let bobs = serde_json::json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        (served.log.append("omega", "bobs-adopt-1", bobs)).unwrap();
        served.sent("omega", "never read");
        let seq = served.sent("alpha", "feed it");

        let lines = served.answering(|| {
            let desk = served.inbox("desk");
            claimed_until(&desk, &["omega", "alpha"], |lines| !lines.is_empty())
        });

        assert_eq!(lines, [line("alpha", seq, "feed it")]);
    }
}
