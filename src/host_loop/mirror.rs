//! Keeps each herd log this host publishes in step with its state files and herdr panes (D277).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::authority::Authority;
use crate::config::Share;
use crate::herd_log::{Batches, HerdLog, LogError, Write};
use crate::herd_state::{self, MailboxCache, Observer};
use crate::herdr::{Agent, AgentStatus, Herdr};
use crate::host_loop::pace::{Clock, LARGEST_BATCH, Pace, SystemClock, next_batch};
use crate::host_loop::requests::{
    LastPublishers, Writer, cant_tell, may_not_have_landed, rate_limited_wait,
};
use crate::host_loop::shepherd_work::ShepherdWork;
use crate::ledger::{AgentRecord, Ledger};
use crate::lock::Lock;
use crate::matching::{follow_continued, mismatched_session};
use crate::share::{self, Left, Sharing};
use crate::tui::watcher::{OpenPanes, Signal, Watch};
use crate::watch::loop_checks::Loop;

/// Runs passes until `stop` is set: every `poll`, and at once when herdr
/// shows a change. herdr is asked for pane states only then, and now and again
/// while a shepherd works on a message ([`ShepherdWork::wants_agents`]).
/// Each pass goes to `passed`, once its failures are printed.
pub fn run(
    mirror: &Mirror,
    herdr: &dyn Herdr,
    watch: &Watch,
    poll: Duration,
    stop: &AtomicBool,
    passed: &dyn Fn(Pass),
) {
    let mut pushed = PushedAgents::default();
    let mut said: Vec<String> = vec![];
    while !stop.load(Ordering::SeqCst) {
        let (pass, watched) = pass_with_pushes(mirror, herdr, &mut pushed);
        for failure in pass.failed.iter().filter(|f| !said.contains(f)) {
            eprintln!("loopherd: {failure}");
        }
        said.clone_from(&pass.failed);
        passed(pass);
        watch.show_open(watched, pushed.open());
        match watch.signals.recv_timeout(poll) {
            Ok(Signal::Invalidated) => pushed.changed(),
            Ok(Signal::Live(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(poll),
        }
    }
}

/// One pass, given herdr's answer when `pushed` wants one, and the panes to
/// subscribe to after it.
pub(super) fn pass_with_pushes(
    mirror: &Mirror,
    herdr: &dyn Herdr,
    pushed: &mut PushedAgents,
) -> (Pass, Vec<String>) {
    if (mirror.shepherds.as_ref()).is_some_and(ShepherdWork::wants_agents) {
        pushed.changed();
    }
    let agents = pushed.read(herdr, mirror.authority.ledger());
    let mut pass = mirror.pass(agents.as_deref());
    let mut watched = pushed.passed(std::mem::take(&mut pass.panes), pass.failed.is_empty());
    if !pass.behind.is_empty() {
        watched = pushed.failed(std::mem::take(&mut pass.behind));
    }
    (pass, watched)
}

/// How long herdr may take to list its agents before a pass goes on without them.
const AGENTS_WAIT: Duration = Duration::from_secs(5);
/// How long passes go without asking a herdr that hung.
const HUNG_BACKOFF: Duration = Duration::from_secs(30);

/// herdr's agents, asked for at the start and after each push, and again on
/// every pass until herdr answers. A herd whose pass fails misses the answer,
/// so herdr is asked once more when that herd is next in step, and neither a
/// failed call nor a failed pass loses a push. A herdr that hangs is left
/// alone for [`HUNG_BACKOFF`], so it doesn't hold up every pass.
pub(super) struct PushedAgents {
    unread: bool,
    /// Whether the pass running now was given herdr's answer.
    in_pass: bool,
    /// The herds herdr's latest answer was applied to.
    applied: BTreeSet<String>,
    /// `None` until herdr has answered.
    open: Option<OpenPanes>,
    /// Each member's ledger session when herdr last answered.
    sessions: BTreeMap<String, Option<String>>,
    /// Each herd's panes when they were last found.
    shown: BTreeMap<String, Vec<String>>,
    wait: Duration,
    retry_at: Option<Instant>,
}

impl Default for PushedAgents {
    fn default() -> Self {
        PushedAgents {
            unread: true,
            in_pass: false,
            applied: BTreeSet::new(),
            open: None,
            sessions: BTreeMap::new(),
            shown: BTreeMap::new(),
            wait: AGENTS_WAIT,
            retry_at: None,
        }
    }
}

impl PushedAgents {
    /// Every pane herdr had open when it last answered, if it has.
    pub(super) fn open(&self) -> Option<OpenPanes> {
        self.open.clone()
    }

    pub(super) fn changed(&mut self) {
        self.unread = true;
    }

    /// herdr's answer to a push some herd still lacks, or `None`. A member's
    /// session changing in `ledger` counts as a push, as its pane may now be on
    /// another than the ledger's. A session Claude continued counts as the one
    /// it continued in, by `ledger`'s members.
    pub(super) fn read(&mut self, herdr: &dyn Herdr, ledger: &dyn Ledger) -> Option<Vec<Agent>> {
        self.in_pass = false;
        // A ledger that can't be read fails the pass, so herdr is asked again.
        let entries = ledger.entries().ok();
        self.unread |= entries.iter().flatten().any(|(name, record)| {
            (self.sessions.get(name)).is_some_and(|session| *session != record.session_id)
        });
        if !self.unread || self.retry_at.is_some_and(|at| Instant::now() < at) {
            return None;
        }
        let asked = Instant::now();
        let answer = herdr.agents_within(self.wait);
        let hung = matches!(answer, Ok(None));
        self.retry_at = hung.then(|| Instant::now() + HUNG_BACKOFF);
        let mut agents = answer.ok()??;
        if let Some(entries) = entries {
            follow_continued(herdr, &mut agents, entries.values());
            let sessions = entries.into_iter().map(|(name, r)| (name, r.session_id));
            self.sessions = sessions.collect();
        }
        self.unread = false;
        self.in_pass = true;
        self.applied.clear();
        let panes = agents.iter().map(|a| a.pane_id.clone()).collect();
        self.open = Some(OpenPanes { asked, panes });
        Some(agents)
    }

    /// Ends the pass [`PushedAgents::read`] began, which brought `synced` in
    /// step, each herd with its panes, and returns the panes to subscribe to.
    /// Unless the pass was `complete`, the herds it missed keep theirs.
    pub(super) fn passed(
        &mut self,
        synced: BTreeMap<String, Vec<String>>,
        complete: bool,
    ) -> Vec<String> {
        if self.in_pass {
            self.applied.extend(synced.keys().cloned());
        } else {
            self.unread |= synced.keys().any(|herd| !self.applied.contains(herd));
        }
        if complete {
            self.shown.clear();
        }
        self.show(synced)
    }

    /// Takes the panes in `found`, of herds a pass failed for or sent only
    /// some of: they are subscribed to, but herdr's answer doesn't count as applied to them.
    pub(super) fn failed(&mut self, found: BTreeMap<String, Vec<String>>) -> Vec<String> {
        self.show(found)
    }

    fn show(&mut self, found: BTreeMap<String, Vec<String>>) -> Vec<String> {
        self.shown.extend(found);
        // herdr refuses a whole subscribe that names one pane it no longer has.
        let shown: BTreeSet<&String> = self
            .shown
            .values()
            .flatten()
            .filter(|pane| (self.open.as_ref()).is_some_and(|open| open.panes.contains(pane)))
            .collect();
        shown.into_iter().cloned().collect()
    }
}

pub struct Mirror<'a> {
    authority: &'a dyn Authority,
    log: &'a dyn HerdLog,
    home: &'a Path,
    writer: Writer,
    publishers: LastPublishers,
    mailboxes: RefCell<MailboxCache>,
    /// The herds this machine shares, the only ones published; `None` publishes every one.
    sharing: Option<Sharing>,
    /// How many events landed, and how many that is out of once those known of now have.
    landed: Cell<usize>,
    of: Cell<usize>,
    /// Whether an event sent got no answer, so that it may have landed.
    unsure: Cell<bool>,
    unsettled: RefCell<BTreeMap<String, Unsettled>>,
    /// The herds whose first publish began here and isn't over.
    arriving: RefCell<BTreeSet<String>>,
    /// [`Sharing::publishing`], while a command publishes through this.
    held: RefCell<Option<Lock>>,
    /// When a command that sends a whole herd may send more; `None` never waits.
    pace: Option<RefCell<Pace>>,
    clock: &'a dyn Clock,
    /// Told how many events landed, of how many, at the start and after each batch.
    progress: Option<&'a dyn Fn(usize, usize)>,
    /// The herds a command here was seen sending, each with its log's cursor then.
    sent_by_command: RefCell<BTreeMap<String, u64>>,
    loops: Arc<Loops>,
    loop_lines: LoopLines,
    pane_sessions: PaneSessions,
    /// Says what the herds' shepherds do with their messages; `None` says nothing.
    shepherds: Option<ShepherdWork<'a>>,
}

/// What the last check of each published herd's loop found, kept by the thread that checks them.
pub type Loops = Mutex<BTreeMap<String, Loop>>;

/// Holds back the loop lines an older authority can't keep.
#[derive(Default)]
struct LoopLines {
    /// When the authority last refused one.
    refused: Cell<Option<Instant>>,
    /// Each herd's as last sent, for an authority that takes them but whose fold leaves them out.
    sent: RefCell<BTreeMap<String, Vec<Value>>>,
}

impl LoopLines {
    /// How long until an authority that refused one is tried again, as it may be updated.
    const RETRY: Duration = Duration::from_secs(10 * 60);

    /// `bodies` without the loop lines the authority of `herd`'s log, begun
    /// `anew` or not, refuses or was already sent.
    fn cut(&self, herd: &str, anew: bool, bodies: Vec<Value>) -> Vec<Value> {
        let (lines, mut bodies): (Vec<Value>, Vec<Value>) =
            bodies.into_iter().partition(is_loop_line);
        let mut sent = self.sent.borrow_mut();
        let sent = sent.entry(herd.to_string()).or_default();
        // One no longer due may be due again.
        sent.retain(|line| !anew && lines.contains(line));
        let refuses = (self.refused.get()).is_some_and(|at| at.elapsed() < LoopLines::RETRY);
        if !refuses {
            bodies.extend(lines.into_iter().filter(|line| !sent.contains(line)));
        }
        bodies
    }

    /// Whether `error`, the answer to `body`, says the authority doesn't know loop lines.
    fn refuses(&self, body: &Value, error: &LogError) -> bool {
        if !is_loop_line(body) || !error.forbidden() {
            return false;
        }
        if self.refused.replace(Some(Instant::now())).is_none() {
            eprintln!(
                "loopherd: warning: the authority doesn't take `out of work` and `merged` lines \
                 yet, so other machines' watches don't show them; update it ({error})"
            );
        }
        true
    }
}

/// Each member's `pane.state` as last sent, by herd and member, for an older
/// authority, whose fold leaves out the session in it.
#[derive(Default)]
struct PaneSessions(RefCell<BTreeMap<(String, String), Value>>);

impl PaneSessions {
    fn sent(&self, herd: &str, body: &Value) {
        if body["kind"] == "pane.state"
            && let Some(member) = body["member"].as_str()
        {
            let key = (herd.to_string(), member.to_string());
            self.0.borrow_mut().insert(key, body.clone());
        }
    }

    /// Adds to `folded`, `herd`'s, the sessions sent that it leaves out, so
    /// they aren't sent again on every push, and their end is sent once.
    fn recall(&self, herd: &str, folded: &mut Value) {
        for ((_, member), body) in self.0.borrow().iter().filter(|((h, _), _)| h == herd) {
            let left_out = folded["panes"][member] == body["state"]
                && folded["pane_sessions"][member].is_null()
                && !body["session"].is_null();
            if left_out {
                folded["pane_sessions"][member] = body["session"].clone();
            }
        }
    }
}

fn is_loop_line(body: &Value) -> bool {
    body["kind"] == herd_state::LOOP_STATE
}

/// A herd this host publishes, and its log's cursor when last read.
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    pub herd: String,
    pub cursor: u64,
}

/// What one [`Mirror::pass`] did.
#[derive(Debug, Default)]
pub struct Pass {
    /// The panes of each herd's unretired members, for the herds brought in step.
    pub panes: BTreeMap<String, Vec<String>>,
    /// As `panes`, for the herds this pass sent as much of as one pass does, and not all.
    pub behind: BTreeMap<String, Vec<String>>,
    /// The herds brought in step, or on their way there, that are this host's.
    pub published: Vec<Published>,
    /// Each herd that couldn't be brought in step, and why.
    pub failed: Vec<String>,
    /// The herds this machine shares, where that says which are published and could be read.
    pub shared: Option<BTreeSet<String>>,
    /// Whether [`Sharing::over`] ended what this publishes by.
    pub over: bool,
}

impl<'a> Mirror<'a> {
    pub fn new(
        authority: &'a dyn Authority,
        log: &'a dyn HerdLog,
        home: &'a Path,
        writer: Writer,
    ) -> Self {
        Mirror {
            authority,
            log,
            home,
            writer,
            publishers: LastPublishers::default(),
            mailboxes: RefCell::default(),
            sharing: None,
            landed: Cell::new(0),
            of: Cell::new(0),
            unsure: Cell::new(false),
            unsettled: RefCell::default(),
            arriving: RefCell::default(),
            held: RefCell::default(),
            pace: None,
            clock: &SystemClock,
            progress: None,
            sent_by_command: RefCell::default(),
            loops: Arc::default(),
            loop_lines: LoopLines::default(),
            pane_sessions: PaneSessions::default(),
            shepherds: None,
        }
    }

    /// Reads who publishes each herd on from where `publishers` did.
    pub fn knowing(self, publishers: LastPublishers) -> Self {
        Mirror { publishers, ..self }
    }

    /// Waits between batches as `pace` says, by `clock`.
    pub fn paced(self, pace: Pace, clock: &'a dyn Clock) -> Self {
        let pace = Some(RefCell::new(pace));
        Mirror {
            pace,
            clock,
            ..self
        }
    }

    /// Tells `progress` how many events landed, of how many.
    pub fn reporting(self, progress: &'a dyn Fn(usize, usize)) -> Self {
        let progress = Some(progress);
        Mirror { progress, ..self }
    }

    /// Publishes what `shepherds` finds the herds' shepherds do.
    pub fn with_shepherds(self, shepherds: ShepherdWork<'a>) -> Self {
        let shepherds = Some(shepherds);
        Mirror { shepherds, ..self }
    }

    /// Says in `herd`'s log, holding `folded`, what its shepherd does with
    /// the messages it read here; adds its pane to `panes`.
    fn tell_shepherd(
        &self,
        herd: &str,
        folded: &Value,
        agents: Option<&[Agent]>,
        panes: &mut Vec<String>,
    ) -> Result<()> {
        let Some(shepherds) = &self.shepherds else {
            return Ok(());
        };
        // Claims name the device, which for a herd's own host is its label.
        let here = match &self.writer {
            Writer::Device(device) => Some(device.as_str()),
            Writer::Authority => self.authority.ledger().host(),
        };
        let check = || self.check(herd);
        let pane = shepherds.tell(self.log, &self.writer, here, herd, folded, agents, &check)?;
        panes.extend(pane);
        Ok(())
    }

    /// Publishes the loop lines `loops` holds for each herd.
    pub fn telling(self, loops: Arc<Loops>) -> Self {
        Mirror { loops, ..self }
    }

    /// Sets `observed`'s loop lines to what `herd`'s last check found.
    fn add_loop(&self, herd: &str, observed: &mut Value, folded: &Value) {
        let loops = self.loops.lock().unwrap_or_else(PoisonError::into_inner);
        add_loop(observed, folded, loops.get(herd));
    }

    /// Publishes only the herds of `sharing`, each cut to what goes up.
    pub fn sharing(self, sharing: Option<Sharing>) -> Self {
        Mirror { sharing, ..self }
    }

    /// Fails when `config.toml`, read again, no longer lets `herd` be published.
    fn check(&self, herd: &str) -> Result<()> {
        match &self.sharing {
            Some(sharing) => sharing.check(herd),
            None => Ok(()),
        }
    }

    /// Appends each herd's differences from its log's fold: every defined
    /// herd, and every herd with a log, so a removal reaches it, except one
    /// another writer publishes, which is that writer's to keep.
    /// `agents` is herdr's latest answer; with `None`, pane states stay as
    /// the log holds them.
    pub fn pass(&self, agents: Option<&[Agent]>) -> Pass {
        let mut pass = Pass::default();
        if let Some(sharing) = &self.sharing {
            if let Err(e) = self.pass_shared(sharing, agents, &mut pass) {
                pass.failed.push(format!("nothing is published: {e:#}"));
            }
            if sharing.over() {
                pass.over = true;
                pass.failed.clear();
            }
            return pass;
        }
        let mut herds = BTreeSet::new();
        match self.authority.herds().names() {
            Ok(names) => herds.extend(names),
            Err(e) => pass.failed.push(format!("the herd definitions: {e:#}")),
        }
        let defined = herds.clone();
        defined.iter().for_each(|herd| self.publishers.forget(herd));
        match self.log.herds() {
            Ok(names) => {
                let logged: Vec<String> = names
                    .into_iter()
                    .filter(|herd| !herds.contains(herd))
                    .collect();
                for herd in logged {
                    match self.publishers.others(&self.writer, self.log, &herd) {
                        Ok(false) => drop(herds.insert(herd)),
                        Ok(true) => {}
                        Err(e) => pass.failed.push(format!("{herd}: {e}")),
                    }
                }
            }
            Err(e) => pass.failed.push(format!("the logs: {e}")),
        }
        let observer = match Observer::new(self.authority, self.home) {
            Ok(observer) => observer,
            Err(e) => {
                pass.failed.push(format!("the stores: {e:#}"));
                return pass;
            }
        };
        for herd in herds {
            match self.sync(&observer, &herd, agents) {
                Ok((panes, cursor)) => {
                    pass.panes.insert(herd.clone(), panes);
                    if defined.contains(&herd) || self.publishers.known_own(&self.writer, &herd) {
                        pass.published.push(Published { herd, cursor });
                    }
                }
                Err(e) => pass.failed.push(format!("{herd}: {e:#}")),
            }
        }
        pass
    }

    /// As [`Mirror::pass`], for the herds of `sharing` alone, read again before
    /// each. A failure means they can't be told, so no more were published.
    fn pass_shared(
        &self,
        sharing: &Sharing,
        agents: Option<&[Agent]>,
        pass: &mut Pass,
    ) -> Result<()> {
        // No other process writes the log this machine's own `serve` holds.
        let _held = match sharing.serving {
            Some(_) => None,
            None => Some(sharing.publishing()?),
        };
        let listed = |shares: BTreeMap<String, Share>| Some(shares.into_keys().collect());
        pass.shared = listed(sharing.now()?);
        let defined = self.authority.herds().names()?;
        let observer = Observer::new(self.authority, self.home)?;
        if sharing.serving.is_some() {
            // One a device gave up may be this machine's now.
            defined.iter().for_each(|herd| self.publishers.forget(herd));
            self.publish_outlived(&defined, pass)?;
        }
        for herd in defined {
            let shares = sharing.now()?;
            let share = shares.get(&herd).copied();
            pass.shared = listed(shares);
            let Some(share) = share else {
                self.sent_by_command.borrow_mut().remove(&herd);
                continue;
            };
            match self.pass_one(sharing, &observer, &herd, share, agents, pass) {
                Ok(Some(cursor)) => pass.published.push(Published { herd, cursor }),
                Ok(None) => {}
                Err(e) => pass.failed.push(format!("{herd}: {e:#}")),
            }
        }
        Ok(())
    }

    /// Brings `herd` in step as far as one pass does, and returns its log's
    /// cursor; `None` where there is nothing of it to host. One that a command
    /// here is sending is left to that, and hosted once its log holds it.
    fn pass_one(
        &self,
        sharing: &Sharing,
        observer: &Observer,
        herd: &str,
        share: Share,
        agents: Option<&[Agent]>,
        pass: &mut Pass,
    ) -> Result<Option<u64>> {
        // No other process writes the log this machine's own `serve` holds.
        let (_sending, most) = match sharing.serving {
            Some(_) => (None, usize::MAX),
            None => match sharing.try_sending(herd)? {
                Some(sending) => (Some(sending), LARGEST_BATCH),
                None => return self.hosted_meanwhile(herd),
            },
        };
        self.sent_by_command.borrow_mut().remove(herd);
        let Some(synced) = self.sync_shared(observer, herd, share, agents, most)? else {
            return Ok(None);
        };
        let panes = match synced.left {
            0 => &mut pass.panes,
            _ => &mut pass.behind,
        };
        panes.insert(herd.into(), synced.panes);
        Ok(Some(synced.cursor))
    }

    /// The cursor `herd`'s log had when a command here was first seen sending
    /// it; `None` until it holds the herd, as this machine's.
    fn hosted_meanwhile(&self, herd: &str) -> Result<Option<u64>> {
        if let Some(cursor) = self.sent_by_command.borrow().get(herd) {
            return Ok(Some(*cursor));
        }
        let (folded, cursor) = self.folded(herd)?;
        if folded["herd"].is_null() || self.published_elsewhere(herd, &folded)?.is_some() {
            return Ok(None);
        }
        let mut sent = self.sent_by_command.borrow_mut();
        sent.insert(herd.into(), cursor);
        Ok(Some(cursor))
    }

    /// Publishes that each herd of this machine's own `serve` that `defined`
    /// no longer names was removed, whether or not `[shared]` lists it still.
    fn publish_outlived(&self, defined: &[String], pass: &mut Pass) -> Result<()> {
        let logged = self.log.herds().map_err(|e| anyhow!(e))?;
        for herd in logged.iter().filter(|herd| !defined.contains(herd)) {
            let removed = match self.publishers.others(&self.writer, self.log, herd) {
                Ok(true) => continue,
                Ok(false) => self.publish_removed(herd, 1),
                Err(e) => Err(anyhow!(e)),
            };
            if let Err(e) = removed {
                pass.failed.push(format!("{herd}: {e:#}"));
            }
        }
        Ok(())
    }

    /// Keeps `loopherd host` from publishing until this drops, but for the
    /// waits of [`Mirror::publish_removed`].
    pub fn hold(&self) -> Result<()> {
        if let Some(sharing) = &self.sharing {
            *self.held.borrow_mut() = Some(sharing.publishing()?);
        }
        Ok(())
    }

    /// Waits `wait`, letting `loopherd host` publish its other herds meanwhile.
    fn give_way(&self, wait: Duration) -> Result<()> {
        let held = self.held.take();
        let holds = held.is_some();
        drop(held);
        self.clock.sleep(wait);
        match holds {
            true => self.hold(),
            false => Ok(()),
        }
    }

    /// Publishes shared herd `herd` until its log holds it whole, waiting out
    /// each `rate_limited`, for a caller that holds [`Sharing::sending`].
    /// Gives up once `tries` tries in a row failed otherwise.
    pub fn publish(
        &self,
        herd: &str,
        share: Share,
        agents: Option<&[Agent]>,
        tries: u32,
    ) -> Result<()> {
        self.retrying(tries, || {
            let observer = Observer::new(self.authority, self.home)?;
            match self.sync_shared(&observer, herd, share, agents, usize::MAX)? {
                None => Err(anyhow!("herd {herd} is no longer defined here")),
                // What changed meanwhile goes with the next.
                Some(synced) => Ok(synced.appended == 0),
            }
        })
    }

    /// Runs `step` until it is done, going on past a failure that may clear
    /// until `tries` in a row had nothing land.
    fn retrying(&self, tries: u32, step: impl Fn() -> Result<bool>) -> Result<()> {
        let mut failed = 0;
        loop {
            let landed = self.landed.get();
            let error = match step() {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    failed = 0;
                    continue;
                }
                Err(e) => e,
            };
            if let Some(LogError::RateLimited { retry_after_ms, .. }) = error.downcast_ref()
                && let Some(wait) = rate_limited_wait(*retry_after_ms)
            {
                self.give_way(wait)?;
                continue;
            }
            let clears = error.downcast_ref().is_some_and(|e: &LogError| {
                may_not_have_landed(e) || matches!(e, LogError::WriteIdReused(_))
            });
            if self.landed.get() > landed {
                failed = 0;
            }
            failed += 1;
            if !clears || failed >= tries {
                return Err(error);
            }
            self.clock.sleep(Duration::from_millis(250) * failed);
        }
    }

    /// Whether anything this mirror sent landed, or may have.
    pub fn may_have_sent(&self) -> bool {
        self.landed.get() > 0 || self.unsure.get()
    }

    /// The events that would bring `herd`'s log, holding `folded`, in step, as
    /// they'd be sent, with the stores they come from and what stays here.
    pub fn first_events(
        &self,
        herd: &str,
        share: Share,
        folded: &Value,
        agents: Option<&[Agent]>,
    ) -> Result<(Vec<Value>, Value, Left)> {
        let observer = Observer::new(self.authority, self.home)?;
        let (observed, _, left) = self.observe_shared(&observer, herd, share, folded, agents)?;
        let bodies = herd_state::diff(folded, &observed).into_iter();
        Ok((bodies.map(as_host).collect(), observed, left))
    }

    /// `herd`'s stores as they go up shared as `share`, its unretired
    /// members' panes, and what stays here.
    fn observe_shared(
        &self,
        observer: &Observer,
        herd: &str,
        share: Share,
        folded: &Value,
        agents: Option<&[Agent]>,
    ) -> Result<(Value, Vec<String>, Left)> {
        let mut observed = observer.observe(herd, &mut self.mailboxes.borrow_mut())?;
        let here = self.authority.ledger().host();
        let marks = self.authority.mailboxes().marks();
        let left = share::cut(&mut observed, folded, herd, share, here, &*marks)?;
        let panes = add_panes(&mut observed, folded, agents, here);
        self.add_loop(herd, &mut observed, folded);
        Ok((observed, panes, left))
    }

    /// Brings shared herd `herd`'s log in step, or `most` events nearer to it;
    /// `None` for one no longer defined here, whose removal is the command's
    /// that removes it, or, on the old `[authority] url`, for one its log says
    /// was removed. Fails on a herd another publishes, unless that one removed it.
    fn sync_shared(
        &self,
        observer: &Observer,
        herd: &str,
        share: Share,
        agents: Option<&[Agent]>,
        most: usize,
    ) -> Result<Option<Synced>> {
        let (mut folded, head) = self.folded(herd)?;
        self.pane_sessions.recall(herd, &mut folded);
        // On the old form only a herd its log still holds is published, and one
        // made under a removed one's name is another.
        if let Some(hosting) = self.sharing.as_ref().and_then(|s| s.hosted.as_ref())
            && folded["herd"].is_null()
        {
            hosting.forget(herd);
            return Ok(None);
        }
        if let Some(publisher) = self.published_elsewhere(herd, &folded)? {
            return Err(anyhow!(
                "{publisher} publishes a herd of that name, so this machine's isn't published; \
                 rename this one (`loopherd herd rename {herd} <name>`)"
            ));
        }
        let (observed, mut panes, _) =
            self.observe_shared(observer, herd, share, &folded, agents)?;
        if observed["herd"].is_null() {
            return Ok(None);
        }
        let changes = herd_state::diff(&folded, &observed);
        let (appended, left) = self.append(herd, head, &folded, changes, most)?;
        self.tell_shepherd(herd, &folded, agents, &mut panes)?;
        Ok(Some(Synced {
            panes,
            cursor: head,
            appended,
            left,
        }))
    }

    /// Who else publishes `herd`, whose log holds `folded`; nobody once it is removed there.
    pub fn published_elsewhere(&self, herd: &str, folded: &Value) -> Result<Option<String>> {
        if folded["herd"].is_null() {
            return Ok(None);
        }
        let theirs =
            (self.publishers.others(&self.writer, self.log, herd)).map_err(|e| anyhow!(e))?;
        if !theirs {
            return Ok(None);
        }
        // Read again next time, as it may have been removed or handed over since.
        let device = self
            .publishers
            .device(self.log, herd)
            .map_err(|e| anyhow!(e))?;
        self.publishers.forget(herd);
        Ok(Some(
            device.unwrap_or_else(|| "the authority itself".into()),
        ))
    }

    /// `herd`'s log folded, `null` with none, and its last event's `seq`.
    pub fn folded(&self, herd: &str) -> Result<(Value, u64)> {
        match self.log.snapshot(herd) {
            Ok(snapshot) => Ok((snapshot.state, snapshot.cursor)),
            Err(LogError::UnknownHerd(_)) => Ok((Value::Null, 0)),
            Err(e) => Err(anyhow!(e)),
        }
    }

    /// Appends `bodies`, or the first `most` of them, to `herd`'s log, whose
    /// last event is `head` and which holds `folded`; returns how many it
    /// appended, and how many are left. Stops once `config.toml` no longer
    /// publishes it. All of a first publish goes under `adopt-<n>`, however
    /// many passes it takes, so that a reader can tell when it is over.
    fn append(
        &self,
        herd: &str,
        head: u64,
        folded: &Value,
        bodies: Vec<Value>,
        most: usize,
    ) -> Result<(usize, usize)> {
        if head == 0 {
            self.arriving.borrow_mut().insert(herd.into());
        }
        let prefix = match self.arriving.borrow().contains(herd) {
            true => "adopt",
            false => "sync",
        };
        let (appended, left) = self.append_as(prefix, herd, head, folded, bodies, most)?;
        if left == 0 {
            self.arriving.borrow_mut().remove(herd);
        }
        Ok((appended, left))
    }

    /// As [`Mirror::append`], under write IDs of `prefix`.
    fn append_as(
        &self,
        prefix: &str,
        herd: &str,
        head: u64,
        folded: &Value,
        bodies: Vec<Value>,
        most: usize,
    ) -> Result<(usize, usize)> {
        let bodies = self.loop_lines.cut(herd, head == 0, bodies);
        let left = bodies.len().saturating_sub(most);
        self.of.set(self.landed.get() + bodies.len());
        self.tell_progress();
        if bodies.is_empty() {
            return Ok((0, 0));
        }
        let bodies: Vec<Value> = bodies.into_iter().take(most).collect();
        let mut order = herd_state::Order::of(folded);
        let alone: Vec<bool> = bodies.iter().map(|body| order.alone(body)).collect();
        let lines: Vec<Value> = bodies.iter().filter(|b| is_loop_line(b)).cloned().collect();
        let name = |n: u64| self.writer.id(&format!("{prefix}-{n}"));
        let (writes, numbered) = {
            let mut unsettled = self.unsettled.borrow_mut();
            let unsettled = unsettled.entry(herd.into()).or_default();
            unsettled.forget_landed(folded);
            unsettled.name(head, bodies.into_iter().map(as_host), name)
        };
        let mut batches = self.log.batches(herd);
        let mut sent = 0;
        while sent < writes.len() {
            let together = match sent {
                // Until the first landed, the herd may have no log, or be another's.
                0 => 1,
                _ => herd_state::together(&alone[sent..]).min(LARGEST_BATCH),
            };
            let batch = &writes[sent..][..next_batch(&writes[sent..], together)];
            if !self.send(herd, &mut *batches, batch, &numbered[sent..])? {
                // They come last, so nothing else is held back.
                return Ok((writes.len() - lines.len(), left));
            }
            sent += batch.len();
        }
        if !lines.is_empty() {
            let mut sent = self.loop_lines.sent.borrow_mut();
            sent.entry(herd.to_string()).or_default().extend(lines);
        }
        Ok((writes.len(), left))
    }

    /// Sends `batch` together, once the pace allows it, its write IDs numbered
    /// as [`Unsettled::name`] says; `false` when the authority doesn't know the
    /// loop lines in it, which nothing follows.
    fn send(
        &self,
        herd: &str,
        batches: &mut dyn Batches,
        batch: &[Write],
        numbered: &[u64],
    ) -> Result<bool> {
        if let Some(pace) = &self.pace {
            let wait = pace.borrow_mut().next(batch.len(), self.clock.now());
            if !wait.is_zero() {
                self.give_way(wait)?;
            }
        }
        self.check(herd)?;
        let answers = batches.append(batch);
        let passed = numbered[..answers.len()].last().copied();
        let (mut again, mut failed) = (vec![], None);
        for (write, answer) in batch.iter().zip(answers) {
            let Err(e) = answer else {
                self.landed.set(self.landed.get() + 1);
                self.pane_sessions.sent(herd, &write.body);
                continue;
            };
            let unsure = may_not_have_landed(&e);
            self.unsure.set(self.unsure.get() || unsure);
            if unsure || matches!(e, LogError::RateLimited { .. }) {
                again.push(write.clone());
            }
            failed = failed.or(Some((write, e)));
        }
        self.tell_progress();
        let mut unsettled = self.unsettled.borrow_mut();
        let unsettled = unsettled.entry(herd.into()).or_default();
        unsettled.writes.retain(|write| !batch.contains(write));
        unsettled.writes.extend(again);
        unsettled.passed = passed.unwrap_or(unsettled.passed);
        let Some((write, error)) = failed else {
            return Ok(true);
        };
        if let LogError::WriteIdReused(_) = error {
            // One before this took numbers past the log's last event, a batch's at most.
            unsettled.passed += LARGEST_BATCH as u64;
        }
        if self.loop_lines.refuses(&write.body, &error) {
            return Ok(false);
        }
        if let (LogError::RateLimited { .. }, Some(pace)) = (&error, &self.pace) {
            pace.borrow_mut().refused(self.clock.now());
        }
        Err(anyhow!(error))
    }

    fn tell_progress(&self) {
        if let Some(progress) = self.progress {
            progress(self.landed.get(), self.of.get());
        }
    }

    /// Publishes `herd` removed, with all it held, for a caller that called
    /// [`Mirror::hold`] and removes it here. Goes on with a removal stopped
    /// partway, whose log names no herd and still holds its members. One
    /// another publishes, or that holds nothing, is left as it is.
    pub fn publish_removed(&self, herd: &str, tries: u32) -> Result<()> {
        self.retrying(tries, || {
            let (folded, head) = self.folded(herd)?;
            let left = herd_state::removal(&folded);
            if left.is_empty() {
                return Ok(true);
            }
            let theirs = self.publishers.others(&self.writer, self.log, herd);
            if theirs.map_err(|e| anyhow!(e))? {
                // Read again next time, as it may have been handed over since.
                self.publishers.forget(herd);
                return Ok(true);
            }
            if self.publishers.may_have_moved(herd) {
                return Err(cant_tell(herd));
            }
            self.append(herd, head, &folded, left, usize::MAX)?;
            Ok(true)
        })
    }

    /// Brings `herd`'s log in step; returns its unretired members' panes and
    /// the cursor it was read at.
    fn sync(
        &self,
        observer: &Observer,
        herd: &str,
        agents: Option<&[Agent]>,
    ) -> Result<(Vec<String>, u64)> {
        let (mut folded, head) = self.folded(herd)?;
        self.pane_sessions.recall(herd, &mut folded);
        let mut observed = observer.observe(herd, &mut self.mailboxes.borrow_mut())?;
        let here = self.authority.ledger().host();
        let mut panes = add_panes(&mut observed, &folded, agents, here);
        self.add_loop(herd, &mut observed, &folded);
        let changes = herd_state::diff(&folded, &observed);
        self.append(herd, head, &folded, changes, usize::MAX)?;
        self.tell_shepherd(herd, &folded, agents, &mut panes)?;
        Ok((panes, head))
    }
}

/// What a herd's last writes leave open, so that the next neither repeat an
/// event nor take a write ID that another has.
#[derive(Default)]
struct Unsettled {
    /// Those that got no answer, which may have landed or do so yet, and those
    /// refused for now.
    writes: Vec<Write>,
    /// The highest number a write ID was sent with, which may be past the log's last event.
    passed: u64,
}

impl Unsettled {
    /// Forgets the mailbox entries that `folded`, the log's state, holds: they
    /// landed unanswered, and one put there again is another write.
    fn forget_landed(&mut self, folded: &Value) {
        self.writes.retain(|Write { body, .. }| {
            let held = body["member"].as_str().map(|m| &folded["mailboxes"][m]);
            let held = held.and_then(Value::as_array);
            body["kind"] != "mailbox.appended"
                || held.is_none_or(|held| !held.contains(&body["entry"]))
        });
    }

    /// Gives each of `bodies`, what a log whose last event is `head` lacks, the
    /// write ID it is to be sent again under, or the next that `name` makes of a
    /// number. Also returns, for each, the highest number used up to it.
    fn name(
        &mut self,
        head: u64,
        bodies: impl Iterator<Item = Value>,
        name: impl Fn(u64) -> String,
    ) -> (Vec<Write>, Vec<u64>) {
        let mut passed = head.max(self.passed);
        // One the log no longer lacks landed, or is out of date.
        let mut sent = std::mem::take(&mut self.writes);
        let named = bodies.map(|body| {
            let write = match sent.iter().position(|write| write.body == body) {
                Some(at) => {
                    let write = sent.remove(at);
                    self.writes.push(write.clone());
                    write
                }
                None => {
                    passed += 1;
                    let id = name(passed);
                    Write { id, body }
                }
            };
            (write, passed)
        });
        named.unzip()
    }
}

/// What [`Mirror::sync_shared`] did.
struct Synced {
    panes: Vec<String>,
    /// The log's last event before it.
    cursor: u64,
    appended: usize,
    /// How many events it still lacks.
    left: usize,
}

/// `body` as the publisher sends it, its actor the host.
fn as_host(mut body: Value) -> Value {
    body["actor"] = Value::from("host");
    body
}

/// Sets each member's pane state, with the session in the pane when it isn't
/// the ledger's: herdr's for an unretired member hosted `here` when `agents`
/// has its answer, continued sessions followed, else the one the log holds. A
/// member hosted elsewhere keeps the handoff the log holds too, as no file
/// here has it.
pub(super) fn add_panes(
    observed: &mut Value,
    folded: &Value,
    agents: Option<&[Agent]>,
    here: Option<&str>,
) -> Vec<String> {
    let mut panes = vec![];
    let members: Vec<(String, Value)> = observed["ledger"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, record)| (name.clone(), record.clone()))
        .collect();
    for (name, record) in members {
        let pane = record["pane_id"].as_str().unwrap_or_default();
        let hosted_here = record["host"]
            .as_str()
            .is_none_or(|host| Some(host) == here);
        let live = hosted_here && record["retired"] != true && !pane.is_empty();
        if live {
            panes.push(pane.to_string());
        }
        let (state, session) = match (agents, live) {
            (Some(agents), true) => (
                Value::from(pane_state(agents, pane)),
                Value::from(other_session(agents, &record)),
            ),
            _ => (
                folded["panes"][&name].clone(),
                folded["pane_sessions"][&name].clone(),
            ),
        };
        if !state.is_null() {
            observed["panes"][&name] = state;
        }
        if !session.is_null() {
            observed["pane_sessions"][&name] = session;
        }
        let handoff = &folded["handoffs"][&name];
        if !hosted_here && !handoff.is_null() {
            observed["handoffs"][&name] = handoff.clone();
        }
    }
    panes
}

/// `newest`, when a herd's newest member was created, as far as `observed`,
/// what goes up of the herd, tells: one that ended before the share stays here.
/// A run whose name was used again since `newest` was read is under `earlier`.
fn newest_going_up(observed: &Value, newest: Option<&str>) -> Value {
    let records = observed["ledger"].as_object().into_iter().flatten();
    let runs = records.flat_map(|(_, record)| {
        let earlier = record["earlier"].as_array().into_iter().flatten();
        earlier.chain([record])
    });
    let going = runs.filter(|record| {
        let slotless = record["no_slot"] == true || !record["attended"].is_null();
        !slotless
    });
    let created = going.filter_map(|record| record["created"].as_str());
    json!(created.filter(|created| Some(*created) <= newest).max())
}

/// Sets the loop lines: those `found`, else the ones the log holds. A streak
/// the log holds stays as it is there, and so does a member's `merged`, which
/// ends only with the member.
fn add_loop(observed: &mut Value, folded: &Value, found: Option<&Loop>) {
    if observed["herd"].is_null() {
        return;
    }
    let was = &folded["loop"];
    let out = match found.and_then(|found| found.out_of_work.as_ref()) {
        None => was["out_of_work"].clone(),
        Some(None) => Value::Null,
        Some(Some(out)) => {
            let newest = newest_going_up(observed, out.newest_member.as_deref());
            let held = &was["out_of_work"];
            match !held.is_null() && held["newest_member"] == newest {
                true => held.clone(),
                false => json!({"newest_member": newest, "refused": out.refused}),
            }
        }
    };
    let mut merged = serde_json::Map::new();
    for (name, record) in observed["ledger"].as_object().into_iter().flatten() {
        if record["retired"] == true {
            continue;
        }
        // One held of an earlier member of the name goes with it.
        let same = folded["ledger"][name]["created"] == record["created"];
        let held = if same {
            &was["merged"][name]
        } else {
            &Value::Null
        };
        let found = found.and_then(|found| found.merged.get(name));
        // One found of an earlier member of the name isn't this one's.
        let found = found.filter(|merged| record["created"] == merged.created);
        // Once a later merge is closed out, only the first is found again, which was told.
        let news = found.filter(|merged| held.is_null() || !merged.prs.is_empty());
        match news.map(|merged| json!(merged.prs)) {
            Some(prs) if held["prs"] != prs => {
                merged.insert(name.clone(), json!({"prs": prs}));
            }
            _ if !held.is_null() => {
                merged.insert(name.clone(), held.clone());
            }
            _ => {}
        }
    }
    observed["loop"] = json!({"out_of_work": out, "merged": merged});
}

/// What herdr shows in `pane`: `working`, `idle`, `blocked` on a dialog, or `gone`.
fn pane_state(agents: &[Agent], pane: &str) -> &'static str {
    match agents.iter().find(|a| a.pane_id == pane).map(|a| a.status) {
        None => "gone",
        Some(AgentStatus::Working) => "working",
        Some(AgentStatus::Blocked) => "blocked",
        Some(AgentStatus::Idle | AgentStatus::Done | AgentStatus::Unknown) => "idle",
    }
}

/// The session herdr shows in the pane of the member `record` holds, when it
/// isn't the one recorded there (D392).
fn other_session(agents: &[Agent], record: &Value) -> Option<String> {
    let record: AgentRecord = serde_json::from_value(record.clone()).ok()?;
    mismatched_session(&record, agents)?.session_id.clone()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::authority::EmbeddedAuthority;
    use crate::gate_runs::{GateRun, Outcome};
    use crate::herd_log::InProcessLog;
    use crate::report::{Body, Entry};
    use crate::share::Hosting;
    use std::sync::Arc;

    const DEFINITION: &str = "repo = \"/src/app\"\n";

    struct Desk {
        dir: tempfile::TempDir,
        authority: EmbeddedAuthority,
        log: InProcessLog,
    }

    impl Desk {
        fn new() -> Desk {
            Desk::in_dir(tempfile::tempdir().unwrap())
        }

        fn hosting_as(label: &str) -> Desk {
            let dir = tempfile::tempdir().unwrap();
            let config = format!("host = \"{label}\"\n");
            std::fs::write(dir.path().join("config.toml"), config).unwrap();
            Desk::in_dir(dir)
        }

        fn in_dir(dir: tempfile::TempDir) -> Desk {
            let authority = EmbeddedAuthority::at(dir.path());
            authority
                .herds()
                .create("alpha", DEFINITION, &[], &|| Ok(()))
                .unwrap();
            Desk {
                dir,
                authority,
                log: InProcessLog::new(crate::herd_state::fold),
            }
        }

        fn pass(&self) {
            let pass = self.mirror().pass(None);
            assert!(pass.failed.is_empty(), "{:?}", pass.failed);
        }

        fn mirror(&self) -> Mirror<'_> {
            Mirror::new(
                &self.authority,
                &self.log,
                self.dir.path(),
                Writer::Authority,
            )
        }

        fn events(&self) -> Vec<(String, Value)> {
            events_in(&self.log)
        }

        /// The events a pass appends, after one pass has caught the log up.
        fn after(&mut self, change: impl FnOnce(&mut EmbeddedAuthority)) -> Vec<(String, Value)> {
            self.pass();
            let before = self.events().len();
            change(&mut self.authority);
            self.pass();
            self.events().split_off(before)
        }

        fn with_member(mut self, name: &str) -> Desk {
            self.authority.ledger_mut().record(member(name)).unwrap();
            self
        }
    }

    fn events_in(log: &dyn HerdLog) -> Vec<(String, Value)> {
        log.read_after("alpha", 0)
            .unwrap()
            .into_iter()
            .map(|e| (e.write_id, e.body))
            .collect()
    }

    fn member(name: &str) -> AgentRecord {
        serde_json::from_value(json!({
            "name": name,
            "pane_id": format!("w1:p{}", name.len()),
            "session_id": null,
            "repo": "/src/app",
            "worktree": null,
            "workspace": "w1",
            "prompt": null,
            "prompt_sent": true,
            "created": "2026-12-17T09:00:00Z",
            "herd": "alpha",
        }))
        .unwrap()
    }

    fn kinds(events: &[(String, Value)]) -> Vec<&str> {
        events
            .iter()
            .map(|(_, body)| body["kind"].as_str().unwrap())
            .collect()
    }

    fn snapshot_is_the_stores(desk: &Desk) {
        let state = desk.log.snapshot("alpha").unwrap().state;
        let observed = herd_state::observe(&desk.authority, "alpha", desk.dir.path()).unwrap();
        assert_eq!(herd_state::mailboxes::uncounted(&state), {
            let mut observed = observed;
            observed["panes"] = state["panes"].clone();
            observed
        });
    }

    fn out_of_work(newest: &str, refused: usize) -> Loop {
        Loop {
            out_of_work: Some(Some(crate::watch::loop_checks::OutOfWork {
                newest_member: Some(newest.into()),
                refused,
            })),
            ..Loop::default()
        }
    }

    fn merged(created: &str, prs: &[u64]) -> Loop {
        let merged = crate::watch::loop_checks::Merged {
            created: created.into(),
            prs: prs.iter().copied().collect(),
        };
        Loop {
            merged: [("ann".to_string(), merged)].into(),
            ..Loop::default()
        }
    }

    /// The loop lines passes of one mirror append to `log`, one pass after each check in `found`.
    fn told_to(desk: &Desk, log: &dyn HerdLog, found: Vec<Loop>) -> Vec<Vec<Value>> {
        let loops = Arc::new(Loops::default());
        let mirror = Mirror::new(&desk.authority, log, desk.dir.path(), Writer::Authority)
            .telling(loops.clone());
        let told = || -> Vec<Value> {
            // Unknown until its first event.
            let events = log.read_after("alpha", 0).unwrap_or_default();
            let bodies = events.into_iter().map(|event| event.body);
            bodies.filter(is_loop_line).collect()
        };
        let mut before = told().len();
        let mut each = vec![];
        for found in found {
            loops.lock().unwrap().insert("alpha".into(), found);
            let pass = mirror.pass(None);
            assert!(pass.failed.is_empty(), "{:?}", pass.failed);
            each.push(told().split_off(before));
            before = told().len();
        }
        each
    }

    fn told(desk: &Desk, found: Vec<Loop>) -> Vec<Vec<Value>> {
        told_to(desk, &desk.log, found)
    }

    /// A desk whose herd had members created at `t1` and `t2`.
    fn desk_with_streaks() -> Desk {
        let mut desk = Desk::new();
        for created in ["t1", "t2"] {
            let mut ended = member(&format!("since-{created}"));
            ended.created = created.into();
            ended.retired = true;
            desk.authority.ledger_mut().record(ended).unwrap();
        }
        desk
    }

    #[test]
    fn a_herd_out_of_work_is_told_once_a_streak_and_its_end() {
        let desk = desk_with_streaks();
        let on = |newest: &str| {
            json!({
                "kind": "loop.state", "actor": "host", "line": "out_of_work", "on": true,
                "newest_member": newest, "refused": 0,
            })
        };
        let none = Loop {
            out_of_work: Some(None),
            ..Loop::default()
        };
        let found = vec![
            out_of_work("t1", 0),
            // More tasks feed refuses is the same streak, as is a check that can't tell.
            out_of_work("t1", 3),
            Loop::default(),
            out_of_work("t2", 0),
            none,
        ];

        let off =
            json!({"kind": "loop.state", "actor": "host", "line": "out_of_work", "on": false});
        assert_eq!(
            told(&desk, found),
            [vec![on("t1")], vec![], vec![], vec![on("t2")], vec![off]]
        );
        assert_eq!(told(&desk, vec![out_of_work("t2", 0)])[0].len(), 1);
        // As after a restart, which has checked nothing yet.
        desk.pass();
        assert!(told(&desk, vec![out_of_work("t2", 0)])[0].is_empty());
    }

    #[test]
    fn a_check_from_before_a_name_was_used_again_is_no_new_streak() {
        let mut desk = Desk::new().with_member("ann");
        let before = || out_of_work("2026-12-17T09:00:00Z", 0);
        assert_eq!(told(&desk, vec![before()])[0].len(), 1);
        let mut ended = member("ann");
        ended.retired = true;
        desk.authority.ledger_mut().record(ended).unwrap();
        let mut again = member("ann");
        again.created = "2026-12-18T09:00:00Z".into();
        desk.authority.ledger_mut().record(again).unwrap();

        assert_eq!(told(&desk, vec![before()]), [Vec::<Value>::new()]);
    }

    #[test]
    fn out_of_work_names_no_member_that_doesnt_go_up() {
        let mut slotless = json!({"created": "t3"});
        slotless["no_slot"] = json!(true);
        let ledger = json!({"ann": {"created": "t1"}, "bob": slotless, "new": {"created": "t9"}});
        let told = |ledger: Value| {
            let mut observed = herd_state::empty();
            observed["herd"] = json!({});
            observed["ledger"] = ledger;
            let found = out_of_work("t5", 0);
            add_loop(&mut observed, &herd_state::empty(), Some(&found));
            observed["loop"]["out_of_work"]["newest_member"].clone()
        };
        // The member from t5 stayed here, and the one from t9 came after the check.
        assert_eq!(told(ledger), "t1");
        assert_eq!(told(json!({})), Value::Null);
        assert_eq!(told(json!({"zed": {"created": "t5"}})), "t5");
        // Its name was used again after the check, so the run it found is an earlier one.
        let reused = json!({"created": "t9", "earlier": [{"created": "t3"}, {"created": "t5"}]});
        assert_eq!(told(json!({"ann": {"created": "t1"}, "zed": reused})), "t5");
        let slotless = json!({"created": "t9", "earlier": [{"created": "t5", "no_slot": true}]});
        assert_eq!(told(json!({"zed": slotless})), Value::Null);
    }

    #[test]
    fn a_members_merge_is_told_once_until_a_later_one_and_not_of_an_earlier_member() {
        let desk = Desk::new().with_member("ann");
        let created = "2026-12-17T09:00:00Z";
        let line = |prs: &[u64]| {
            json!({
                "kind": "loop.state", "actor": "host", "line": "merged", "member": "ann", "prs": prs,
            })
        };
        let found = vec![
            merged("2026-12-16T09:00:00Z", &[]),
            merged(created, &[]),
            merged(created, &[]),
            Loop::default(),
            merged(created, &[7]),
            // after_merge ran for it, and the member stays open.
            merged(created, &[]),
            merged(created, &[9]),
        ];

        assert_eq!(
            told(&desk, found),
            [
                vec![],
                vec![line(&[])],
                vec![],
                vec![],
                vec![line(&[7])],
                vec![],
                vec![line(&[9])]
            ]
        );
    }

    #[test]
    fn a_member_that_took_a_merged_ones_name_between_passes_has_its_own_merge_told() {
        let mut desk = Desk::new().with_member("ann");
        assert_eq!(
            told(&desk, vec![merged("2026-12-17T09:00:00Z", &[])])[0].len(),
            1
        );
        let created = "2026-12-18T09:00:00Z";
        let mut again = member("ann");
        again.created = created.into();
        desk.authority.ledger_mut().record(again).unwrap();

        let passes = told(&desk, vec![Loop::default(), merged(created, &[])]);

        assert_eq!(passes.iter().map(Vec::len).collect::<Vec<_>>(), [0, 1]);
    }

    /// A log on an older authority, which refuses the loop lines or takes them and folds nothing.
    struct Older {
        log: InProcessLog,
        refuses: bool,
        asked: std::sync::atomic::AtomicUsize,
    }

    impl Older {
        fn new(refuses: bool) -> Older {
            let fold = |state: &mut Value, event: &crate::herd_log::Event| {
                if !is_loop_line(&event.body) {
                    herd_state::fold(state, event);
                }
                state.as_object_mut().unwrap().remove("loop");
            };
            Older {
                log: InProcessLog::new(fold),
                refuses,
                asked: Default::default(),
            }
        }
    }

    impl HerdLog for Older {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            body: Value,
        ) -> Result<crate::herd_log::Appended, LogError> {
            if is_loop_line(&body) {
                self.asked.fetch_add(1, Ordering::SeqCst);
                if self.refuses {
                    return Err(LogError::Transport("forbidden: only its state".into()));
                }
            }
            self.log.append(herd, write_id, body)
        }

        fn read_after(
            &self,
            herd: &str,
            cursor: u64,
        ) -> Result<Vec<crate::herd_log::Event>, LogError> {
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

    #[test]
    fn an_authority_that_refuses_loop_lines_is_not_asked_each_pass_and_gets_all_else() {
        let mut desk = Desk::new();
        let older = Older::new(true);
        let checks = || vec![out_of_work("t1", 0), out_of_work("t2", 0)];

        assert!(told_to(&desk, &older, checks()).concat().is_empty());

        assert_eq!(older.asked.load(Ordering::SeqCst), 1);
        desk.authority.ledger_mut().record(member("ann")).unwrap();
        assert!(told_to(&desk, &older, checks()).concat().is_empty());
        let state = older.snapshot("alpha").unwrap().state;
        assert!(state["ledger"]["ann"].is_object(), "{state}");
    }

    #[test]
    fn an_authority_whose_fold_leaves_loop_lines_out_is_sent_each_once() {
        let desk = desk_with_streaks().with_member("ann");
        let older = Older::new(false);
        let again = || out_of_work("t1", 0);
        let and_merged = Loop {
            merged: merged("2026-12-17T09:00:00Z", &[]).merged,
            ..again()
        };

        let checks = vec![again(), again(), and_merged, out_of_work("t2", 0)];
        let sent = told_to(&desk, &older, checks);

        let counts: Vec<usize> = sent.iter().map(Vec::len).collect();
        assert_eq!(counts, [1, 0, 1, 1]);
    }

    #[test]
    fn every_event_the_mirror_appends_names_the_host_as_its_actor() {
        let mut desk = Desk::new().with_member("ann");
        desk.after(|a| {
            a.paused()
                .write("alpha", "2026-12-17T10:00:00Z", Some("lunch"))
                .unwrap()
        });
        let events = desk.events();
        assert!(events.len() > 2, "{events:?}");
        for (_, body) in events {
            assert_eq!(body["actor"], "host", "{body}");
        }
    }

    #[test]
    fn a_herds_first_events_are_adopted_and_fold_to_its_definition() {
        let desk = Desk::new();
        desk.pass();
        let events = desk.events();
        assert_eq!(
            events,
            [(
                "authority:adopt-1".to_string(),
                json!({"kind": "herd.defined", "actor": "host", "definition": DEFINITION, "prompts": {}})
            )]
        );
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["herd"]["definition"], DEFINITION);
    }

    #[test]
    fn a_device_publishing_to_a_remote_authority_writes_under_its_own_name() {
        let desk = Desk::new();
        let publish = || {
            let desktop = Writer::Device("desktop".into());
            let mirror = Mirror::new(&desk.authority, &desk.log, desk.dir.path(), desktop);
            assert!(mirror.pass(None).failed.is_empty());
        };
        publish();
        desk.authority
            .paused()
            .write("alpha", "2026-12-17T10:00:00Z", None)
            .unwrap();
        publish();
        let ids: Vec<String> = desk.events().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["desktop-adopt-1", "desktop-sync-2"]);
    }

    #[test]
    fn a_herd_another_writer_adopted_is_left_to_it_and_one_adopted_here_is_published_removed() {
        let desk = Desk::new();
        let published = json!({"kind": "herd.defined", "actor": "host", "definition": DEFINITION, "prompts": {}});
        desk.log
            .append("gamma", "desktop-adopt-1", published)
            .unwrap();
        desk.pass();
        std::fs::remove_file(desk.dir.path().join("herds/alpha.toml")).unwrap();
        desk.pass();

        let gamma = desk.log.read_after("gamma", 0).unwrap();
        assert_eq!(gamma.len(), 1, "{gamma:?}");
        let removed = desk.events().pop().unwrap();
        assert_eq!(
            removed,
            (
                "authority:sync-2".to_string(),
                json!({"kind": "herd.removed", "actor": "host"})
            )
        );
    }

    #[test]
    fn a_herd_removed_here_that_another_host_took_over_is_left_to_it_until_defined_here_again() {
        let desk = Desk::new();
        let desktop = Writer::Device("desktop".into());
        let mirror = Mirror::new(&desk.authority, &desk.log, desk.dir.path(), desktop);
        assert!(mirror.pass(None).failed.is_empty());
        std::fs::remove_file(desk.dir.path().join("herds/alpha.toml")).unwrap();
        assert!(mirror.pass(None).failed.is_empty());
        assert_eq!(kinds(&desk.events()), ["herd.defined", "herd.removed"]);

        let taken = json!({"kind": "herd.defined", "actor": "host", "definition": DEFINITION, "prompts": {}});
        desk.log.append("alpha", "laptop-sync-3", taken).unwrap();
        let pass = mirror.pass(None);

        assert!(pass.failed.is_empty(), "{:?}", pass.failed);
        assert_eq!(pass.published, []);
        assert_eq!(desk.events().last().unwrap().0, "laptop-sync-3");

        let edited = "repo = \"/src/other\"\n";
        (desk.authority.herds())
            .create("alpha", edited, &[], &|| Ok(()))
            .unwrap();
        assert!(mirror.pass(None).failed.is_empty());
        std::fs::remove_file(desk.dir.path().join("herds/alpha.toml")).unwrap();
        assert!(mirror.pass(None).failed.is_empty());
        let events = desk.events().split_off(3);
        assert_eq!(kinds(&events), ["herd.defined", "herd.removed"]);
        assert_eq!(events[1].0, "desktop-sync-5");
    }

    #[test]
    fn a_herd_a_client_wrote_to_first_is_still_published_removed_once_removed_here() {
        let desk = Desk::new();
        let resume = json!({"kind": "request", "verb": "resume"});
        desk.log.append("alpha", "laptop-1", resume).unwrap();
        desk.pass();
        std::fs::remove_file(desk.dir.path().join("herds/alpha.toml")).unwrap();
        desk.pass();
        let (_, last) = desk.events().pop().unwrap();
        assert_eq!(last, json!({"kind": "herd.removed", "actor": "host"}));
    }

    #[test]
    fn a_hook_style_mailbox_append_is_one_event_with_a_sync_id() {
        let mut desk = Desk::new().with_member("ann");
        let entry = Entry::new(
            std::time::UNIX_EPOCH,
            Body::Done {
                text: "shipped".into(),
            },
        );
        let appended = desk.after(|a| a.mailboxes().append("ann", &entry).unwrap());
        assert_eq!(
            appended,
            [(
                "authority:sync-3".to_string(),
                json!({
                    "kind": "mailbox.appended", "actor": "host",
                    "member": "ann",
                    "index": 0,
                    "entry": {"at": "1970-01-01T00:00:00.000000000Z", "kind": "done", "text": "shipped"},
                })
            )]
        );
        snapshot_is_the_stores(&desk);
    }

    fn done(text: &str) -> Entry {
        Entry::new(std::time::UNIX_EPOCH, Body::Done { text: text.into() })
    }

    #[test]
    fn a_cut_mailbox_is_published_no_further_until_an_entry_comes_and_its_file_stays_whole() {
        let mut desk = Desk::new().with_member("ann");
        let sent = desk.after(|a| {
            for n in 0..510 {
                a.mailboxes().append("ann", &done(&n.to_string())).unwrap();
            }
        });
        let cut = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(cut["mailbox_cuts"]["ann"]["start"], 10);
        assert!(sent.len() >= 510, "{}", sent.len());

        assert_eq!(desk.after(|_| {}), []);
        let one = desk.after(|a| a.mailboxes().append("ann", &done("510")).unwrap());

        assert_eq!(one.len(), 1, "{one:?}");
        assert_eq!(one[0].1["index"], 510);
        let (held, _) = desk.authority.mailboxes().history("ann").unwrap();
        assert_eq!(held.len(), 511);
        assert_eq!(held[0], done("0"));
    }

    /// Folds mailboxes as loopherd did before they had limits.
    fn unlimited(state: &mut Value, event: &crate::herd_log::Event) {
        if !state.is_object() {
            *state = herd_state::empty();
            let stores = state.as_object_mut().unwrap();
            stores.remove("mailbox_cuts");
            stores.remove("mailbox_sizes");
        }
        let member = event.body["member"].as_str().unwrap();
        match event.body["kind"].as_str().unwrap() {
            "ledger.member_set" => state["ledger"][member] = event.body["record"].clone(),
            _ if state["mailboxes"][member].is_null() => {
                state["mailboxes"][member] = json!([event.body["entry"]])
            }
            _ => {
                let entries = state["mailboxes"][member].as_array_mut().unwrap();
                entries.push(event.body["entry"].clone());
            }
        }
    }

    #[test]
    fn a_log_from_before_the_limits_is_cut_whether_or_not_it_was_compacted() {
        for compacted in [0, 560] {
            let dir = tempfile::tempdir().unwrap();
            {
                let log = crate::serve::JournaledLog::open(dir.path(), unlimited).unwrap();
                let set = json!({"kind": "ledger.member_set", "member": "ann", "record": {"name": "ann"}});
                log.append("alpha", "authority:adopt-1", set).unwrap();
                for index in 0..600 {
                    let body = json!({"kind": "mailbox.appended", "member": "ann", "index": index, "entry": done(&index.to_string())});
                    let id = format!("authority:sync-{index}");
                    log.append("alpha", &id, body).unwrap();
                }
                log.compact("alpha", compacted).unwrap();
            }

            let log = crate::serve::JournaledLog::open(dir.path(), herd_state::fold).unwrap();
            let state = log.snapshot("alpha").unwrap().state;

            assert_eq!(state["mailbox_cuts"], json!({"ann": {"start": 100}}));
            assert_eq!(state["mailboxes"]["ann"].as_array().unwrap().len(), 500);
            assert_eq!(state["mailboxes"]["ann"][0]["text"], "100");
        }
    }

    #[test]
    fn a_pause_and_its_clearing_are_one_event_each() {
        let mut desk = Desk::new();
        let paused = desk.after(|a| {
            a.paused()
                .write("alpha", "2026-12-17T10:00:00Z", Some("lunch"))
                .unwrap()
        });
        assert_eq!(
            appended_bodies(&paused),
            [
                json!({"kind": "paused.set", "actor": "host", "since": "2026-12-17T10:00:00Z", "reason": "lunch"})
            ]
        );
        let cleared = desk.after(|a| {
            a.paused().remove("alpha").unwrap();
        });
        assert_eq!(
            appended_bodies(&cleared),
            [json!({"kind": "paused.cleared", "actor": "host"})]
        );
    }

    #[test]
    fn a_herd_edit_is_one_definition_with_its_prompt_files() {
        let mut desk = Desk::new();
        let edited = "repo = \"/src/app\"\n[lead]\nprompt_file = \"alpha-lead.md\"\n";
        let events = desk.after(|a| {
            a.herds()
                .create_prompt(Path::new("alpha-lead.md"), "lead well")
                .unwrap();
            let change = Box::new(|_: &str, _: &Path| Ok(Some(edited.to_string())));
            a.herds().update("alpha", change).unwrap();
        });
        assert_eq!(
            appended_bodies(&events),
            [json!({
                "kind": "herd.defined", "actor": "host",
                "definition": edited,
                "prompts": {"alpha-lead.md": "lead well"},
            })]
        );
    }

    #[test]
    fn a_members_removal_is_one_event_that_drops_everything_of_its() {
        let mut desk = Desk::new().with_member("ann");
        desk.authority
            .ledger_mut()
            .update("ann", &mut |r| {
                r.retired = true;
                Ok(())
            })
            .unwrap();
        desk.authority
            .mailboxes()
            .marks()
            .write("ann", "fired", "x")
            .unwrap();
        let removed = desk.after(|a| {
            a.ledger_mut()
                .remove_herd("alpha", &mut |_| Ok(()))
                .unwrap();
        });
        assert_eq!(
            appended_bodies(&removed),
            [json!({"kind": "ledger.member_removed", "actor": "host", "member": "ann"})]
        );
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(
            (&state["ledger"], &state["marks"]),
            (&json!({}), &json!({}))
        );
    }

    #[test]
    fn marks_are_set_and_removed_without_their_locks() {
        let mut desk = Desk::new().with_member("ann");
        let set = desk.after(|a| {
            let marks = a.mailboxes().marks();
            marks.write("ann", "merges", "pr 7").unwrap();
            marks.create_new("ann", "blocked").unwrap();
        });
        assert_eq!(
            appended_bodies(&set),
            [
                json!({"kind": "marks.set", "actor": "host", "member": "ann", "mark": "blocked", "text": ""}),
                json!({"kind": "marks.set", "actor": "host", "member": "ann", "mark": "merges", "text": "pr 7"}),
            ]
        );
        let removed = desk.after(|a| a.mailboxes().marks().remove("ann", "blocked").unwrap());
        assert_eq!(
            appended_bodies(&removed),
            [json!({"kind": "marks.removed", "actor": "host", "member": "ann", "mark": "blocked"})]
        );
        snapshot_is_the_stores(&desk);
    }

    fn gate_run(head: &str) -> GateRun {
        GateRun {
            member: Some("ann".into()),
            head: head.into(),
            base: "origin/main".into(),
            base_sha: "def".into(),
            queued: None,
            started: "2026-12-17T10:00:00Z".into(),
            ended: "2026-12-17T10:05:00Z".into(),
            outcome: Outcome::Pass,
        }
    }

    #[test]
    fn a_gate_run_is_recorded_at_its_index() {
        let mut desk = Desk::new();
        let run = gate_run("abc");
        let recorded = desk.after(|a| a.gates().record("alpha", &run).unwrap());
        assert_eq!(kinds(&recorded), ["gates.recorded"]);
        assert_eq!(recorded[0].1["index"], 0);
        assert_eq!(recorded[0].1["run"]["head"], "abc");
    }

    #[test]
    fn a_gate_files_second_rotation_drops_only_the_runs_it_dropped() {
        let mut desk = Desk::new();
        let gates = desk.dir.path().join("gates");
        let rotate =
            || std::fs::rename(gates.join("alpha.jsonl"), gates.join("alpha.jsonl.1")).unwrap();
        desk.after(|a| {
            for head in ["a", "b"] {
                a.gates().record("alpha", &gate_run(head)).unwrap();
            }
        });
        desk.after(|a| {
            rotate();
            a.gates().record("alpha", &gate_run("c")).unwrap();
        });
        let second = desk.after(|a| {
            rotate();
            a.gates().record("alpha", &gate_run("d")).unwrap();
        });
        assert_eq!(
            appended_bodies(&second),
            [
                json!({"kind": "gates.trimmed", "actor": "host", "count": 2}),
                json!({"kind": "gates.recorded", "actor": "host", "index": 1, "run": gate_run("d")}),
            ]
        );
        snapshot_is_the_stores(&desk);
    }

    #[test]
    fn a_handoff_is_served_as_its_member_and_time_alone() {
        let mut desk = Desk::new().with_member("ann");
        let state = desk.dir.path().to_path_buf();
        let written = desk.after(|_| {
            let path = crate::handoff::path(&state, "ann");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "secret plans in /home/me").unwrap();
        });
        assert_eq!(kinds(&written), ["handoff.written"]);
        let body = written[0].1.as_object().unwrap();
        let fields: Vec<&str> = body.keys().map(String::as_str).collect();
        assert_eq!(fields, ["kind", "member", "written_at", "actor"]);
        assert!(body["written_at"].as_str().unwrap().ends_with('Z'));
        let handoff = desk.authority.handoffs().find("ann").unwrap();
        let aside = desk.after(|a| {
            a.handoffs().set_aside("ann", &handoff).unwrap();
        });
        assert_eq!(
            appended_bodies(&aside),
            [json!({"kind": "handoff.set_aside", "actor": "host", "member": "ann"})]
        );
    }

    #[test]
    fn a_pass_with_nothing_changed_appends_nothing() {
        let mut desk = Desk::new().with_member("ann");
        assert_eq!(desk.after(|_| {}), []);
    }

    #[test]
    fn a_restart_adopts_nothing_twice_and_brings_what_changed_while_down() {
        let desk = Desk::new().with_member("ann");
        let logs = desk.dir.path().join("authority/log");
        let mirror_into = |log: &dyn HerdLog| {
            let pass =
                Mirror::new(&desk.authority, log, desk.dir.path(), Writer::Authority).pass(None);
            assert!(pass.failed.is_empty(), "{:?}", pass.failed);
        };
        let first = {
            let log = crate::serve::JournaledLog::open(&logs, herd_state::fold).unwrap();
            mirror_into(&log);
            events_in(&log)
        };
        assert!(
            first
                .iter()
                .all(|(id, _)| id.starts_with("authority:adopt-"))
        );
        let restarted = crate::serve::JournaledLog::open(&logs, herd_state::fold).unwrap();
        mirror_into(&restarted);
        assert_eq!(events_in(&restarted), first);
        drop(restarted);
        desk.authority
            .paused()
            .write("alpha", "2026-12-17T10:00:00Z", None)
            .unwrap();
        let restarted = crate::serve::JournaledLog::open(&logs, herd_state::fold).unwrap();
        mirror_into(&restarted);
        let after = events_in(&restarted).split_off(first.len());
        let id = format!("authority:sync-{}", first.len() + 1);
        assert_eq!(
            after,
            [(
                id,
                json!({"kind": "paused.set", "actor": "host", "since": "2026-12-17T10:00:00Z", "reason": null})
            )]
        );
    }

    #[test]
    fn a_member_hosted_elsewhere_gets_no_pane_state_here_and_its_pane_is_not_watched() {
        let mut desk = Desk::hosting_as("desktop");
        for (name, host) in [("ann", "laptop"), ("bobby", "desktop")] {
            let record = AgentRecord {
                host: Some(host.into()),
                ..member(name)
            };
            desk.authority.ledger_mut().record(record).unwrap();
        }

        let pass = desk.mirror().pass(Some(&[]));

        assert!(pass.failed.is_empty(), "{:?}", pass.failed);
        assert_eq!(pass.panes["alpha"], ["w1:p5"]);
        let panes: Vec<Value> = desk
            .events()
            .into_iter()
            .filter(|(_, body)| body["kind"] == "pane.state")
            .map(|(_, body)| body)
            .collect();
        assert_eq!(
            panes,
            [json!({"kind": "pane.state", "actor": "host", "member": "bobby", "state": "gone"})]
        );
    }

    #[test]
    fn a_member_hosted_elsewhere_keeps_the_handoff_and_pane_state_its_host_sent() {
        let desk = Desk::hosting_as("desktop");
        let record = AgentRecord {
            host: Some("laptop".into()),
            ..member("ann")
        };
        let mut authority = EmbeddedAuthority::at(desk.dir.path());
        authority.ledger_mut().record(record).unwrap();
        desk.pass();
        let sent = [
            json!({"kind": "handoff.written", "member": "ann", "written_at": "2026-12-17T10:00:00Z"}),
            json!({"kind": "pane.state", "member": "ann", "state": "working"}),
        ];
        for (n, body) in sent.into_iter().enumerate() {
            desk.log
                .append("alpha", &format!("authority:sent-{n}"), body)
                .unwrap();
        }
        let before = desk.events().len();

        desk.pass();

        assert_eq!(desk.events().split_off(before), []);
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(
            (&state["handoffs"]["ann"], &state["panes"]["ann"]),
            (
                &json!({"written_at": "2026-12-17T10:00:00Z"}),
                &json!("working")
            )
        );
    }

    /// Stops the mirror however the thread holding it ends, a failed assertion included.
    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn appended_bodies(events: &[(String, Value)]) -> Vec<Value> {
        assert!(
            events
                .iter()
                .all(|(id, _)| id.starts_with("authority:sync-"))
        );
        events.iter().map(|(_, body)| body.clone()).collect()
    }

    #[test]
    fn pane_states_come_from_herdrs_events_for_unretired_members() {
        use crate::herdr::events::Subscription;
        use crate::herdr::fake::{FakeHerdr, FakeSubscriber, Which};
        use std::time::Instant;

        let desk = Desk::new().with_member("ann").with_member("bobby");
        let herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), None, "w1:p3");
        herdr.set_status("ann", AgentStatus::Working);
        let subscriber = FakeSubscriber::default();
        subscriber.only_panes(&["w1:p3"]);
        let watch = crate::tui::watcher::watch(subscriber.clone());
        let stop = AtomicBool::new(false);
        let panes = |log: &InProcessLog| -> Vec<Value> {
            events_in(log)
                .into_iter()
                .filter(|(_, body)| body["kind"] == "pane.state")
                .map(|(_, body)| body)
                .collect()
        };
        let seen = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let _stops_the_mirror = StopOnDrop(&stop);
                let until = |what: &dyn Fn() -> bool| {
                    let given_up = Instant::now() + Duration::from_secs(10);
                    while !what() {
                        assert!(Instant::now() < given_up, "timed out");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                };
                let status = Subscription::AgentStatusChanged("w1:p3".into());
                until(&|| subscriber.open().contains(&vec![status.clone()]));
                until(&|| panes(&desk.log).len() == 2);
                herdr.set_status("ann", AgentStatus::Blocked);
                subscriber.push(Which::Status);
                until(&|| panes(&desk.log).len() == 3);
            });
            run(
                &desk.mirror(),
                &herdr,
                &watch,
                Duration::from_millis(10),
                &stop,
                &|_| {},
            );
            watcher.join().unwrap();
            panes(&desk.log)
        });
        assert_eq!(
            seen,
            [
                json!({"kind": "pane.state", "actor": "host", "member": "ann", "state": "working"}),
                json!({"kind": "pane.state", "actor": "host", "member": "bobby", "state": "gone"}),
                json!({"kind": "pane.state", "actor": "host", "member": "ann", "state": "blocked"}),
            ]
        );
    }

    #[test]
    fn a_device_publishes_a_pane_state_once_under_its_own_sync_id() {
        use crate::herdr::fake::FakeHerdr;

        let desk = Desk::new().with_member("ann");
        let herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), None, "w1:p3");
        herdr.set_status("ann", AgentStatus::Working);
        let desktop = Writer::Device("desktop".into());
        let mirror = Mirror::new(&desk.authority, &desk.log, desk.dir.path(), desktop);
        assert!(mirror.pass(None).failed.is_empty());
        let adopted = desk.events().len();

        let agents = herdr.agents().unwrap();
        assert!(mirror.pass(Some(&agents)).failed.is_empty());
        assert!(mirror.pass(Some(&agents)).failed.is_empty());

        assert_eq!(
            desk.events().split_off(adopted),
            [(
                format!("desktop-sync-{}", adopted + 1),
                json!({"kind": "pane.state", "actor": "host", "member": "ann", "state": "working"})
            )]
        );
    }

    /// The `state` and `session` of each `pane.state` passes of one mirror
    /// append to `log`, one pass after a push showing `ann`, recorded in
    /// session `own`, in each of `sessions`.
    fn sessions_told(log: &InProcessLog, sessions: &[&str]) -> Vec<Value> {
        use crate::herdr::fake::FakeHerdr;

        let mut desk = Desk::new();
        let mut ann = member("ann");
        ann.session_id = Some("own".into());
        desk.authority.ledger_mut().record(ann).unwrap();
        let mirror = Mirror::new(&desk.authority, log, desk.dir.path(), Writer::Authority);
        let mut pushed = PushedAgents::default();
        for session in sessions {
            let herdr = FakeHerdr::new(&[])
                .with_raw_agent(Agent {
                    name: Some("ann".into()),
                    pane_id: "w1:p3".into(),
                    tab_id: "w1:t1".into(),
                    status: AgentStatus::Working,
                    session_id: Some(session.to_string()),
                    launch_pending: false,
                    cwd: None,
                    title: None,
                    display_agent: None,
                })
                .with_continuation("continued", "own");
            pushed.changed();
            let (pass, _) = pass_with_pushes(&mirror, &herdr, &mut pushed);
            assert!(pass.failed.is_empty(), "{:?}", pass.failed);
        }
        let bodies = events_in(log).into_iter().map(|(_, body)| body);
        let panes = bodies.filter(|body| body["kind"] == "pane.state");
        panes
            .map(|b| json!([b["state"], b.get("session")]))
            .collect()
    }

    #[test]
    fn a_pane_on_another_session_is_told_with_it_until_it_is_back_on_the_members_own() {
        let log = InProcessLog::new(herd_state::fold);

        let told = sessions_told(&log, &["own", "other", "other"]);

        assert_eq!(
            told,
            [json!(["working", null]), json!(["working", "other"])]
        );
        let state = log.snapshot("alpha").unwrap().state;
        // A reader from before sessions were told reads this alone.
        assert_eq!(state["panes"]["ann"], "working");
        assert_eq!(state["pane_sessions"]["ann"], "other");
    }

    #[test]
    fn a_ledger_session_that_changes_with_no_push_is_compared_with_the_panes_again() {
        use crate::herdr::fake::FakeHerdr;

        let mut desk = Desk::new().with_member("ann");
        let herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), Some("own"), "w1:p3");
        let mut pushed = PushedAgents::default();
        let mut told_with = |session: &str| {
            let set = &mut |ann: &mut AgentRecord| {
                ann.session_id = Some(session.into());
                Ok(())
            };
            desk.authority.ledger_mut().update("ann", set).unwrap();
            let before = herdr.calls();
            for _ in 0..3 {
                let (pass, _) = pass_with_pushes(&desk.mirror(), &herdr, &mut pushed);
                assert!(pass.failed.is_empty(), "{:?}", pass.failed);
            }
            let state = desk.log.snapshot("alpha").unwrap().state;
            (
                herdr.calls() - before,
                state["pane_sessions"]["ann"].clone(),
            )
        };

        assert_eq!(told_with("own"), (1, Value::Null));
        assert_eq!(told_with("taken"), (1, json!("own")));
        assert_eq!(told_with("own"), (1, Value::Null));
    }

    #[test]
    fn a_pane_on_a_session_continued_in_the_members_own_is_told_without_it() {
        let log = InProcessLog::new(herd_state::fold);
        assert_eq!(
            sessions_told(&log, &["continued"]),
            [json!(["working", null])]
        );
    }

    #[test]
    fn an_older_authority_is_told_a_panes_other_session_and_its_end_once_each() {
        let older = InProcessLog::new(|state, event| {
            herd_state::fold(state, event);
            if let Some(state) = state.as_object_mut() {
                state.remove("pane_sessions");
            }
        });

        let told = sessions_told(&older, &["other", "other", "other", "own", "own"]);

        assert_eq!(
            told,
            [json!(["working", "other"]), json!(["working", null])]
        );
    }

    #[test]
    fn a_push_whose_herdr_read_fails_is_read_again_on_the_next_pass() {
        use crate::herdr::fake::{FakeHerdr, FakeSubscriber, Which};
        use std::time::Instant;

        let desk = Desk::new().with_member("ann");
        let herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), None, "w1:p3");
        herdr.set_status("ann", AgentStatus::Working);
        let subscriber = FakeSubscriber::default();
        let watch = crate::tui::watcher::watch(subscriber.clone());
        let stop = AtomicBool::new(false);
        let shown = || {
            desk.log.snapshot("alpha").ok()?.state["panes"]["ann"]
                .as_str()
                .map(str::to_string)
        };
        let becomes = |state: &str| {
            let given_up = Instant::now() + Duration::from_secs(10);
            while shown().as_deref() != Some(state) && Instant::now() < given_up {
                std::thread::sleep(Duration::from_millis(5));
            }
            shown()
        };

        let after_push = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let _stops_the_mirror = StopOnDrop(&stop);
                assert_eq!(becomes("working").as_deref(), Some("working"));
                let given_up = Instant::now() + Duration::from_secs(10);
                while subscriber.open().is_empty() {
                    assert!(Instant::now() < given_up, "never subscribed");
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(100));
                herdr.fail_next_agents(1);
                herdr.set_status("ann", AgentStatus::Blocked);
                subscriber.push(Which::Lifecycle);
                becomes("blocked")
            });
            run(
                &desk.mirror(),
                &herdr,
                &watch,
                Duration::from_millis(10),
                &stop,
                &|_| {},
            );
            watcher.join().unwrap()
        });

        assert_eq!(after_push.as_deref(), Some("blocked"));
    }

    #[test]
    fn a_hung_herdr_is_asked_once_per_backoff_even_as_pushes_come() {
        use crate::herdr::fake::FakeHerdr;

        let (answer, gate) = std::sync::mpsc::channel();
        let mut herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), None, "w1:p3");
        herdr.agents_gate = Some(gate.into());
        let ledger = crate::ledger::MemLedger::default();
        let mut pushed = PushedAgents {
            wait: Duration::from_millis(20),
            ..PushedAgents::default()
        };

        assert!(pushed.read(&herdr, &ledger).is_none());
        answer.send(()).unwrap();
        for _ in 0..3 {
            pushed.changed();
            assert!(pushed.open().is_none(), "nothing known of herdr's panes");
            assert!(
                pushed.read(&herdr, &ledger).is_none(),
                "asked within the backoff"
            );
        }

        pushed.retry_at = Some(Instant::now());
        let agents = pushed
            .read(&herdr, &ledger)
            .expect("asked again after the backoff");
        assert_eq!(agents[0].pane_id, "w1:p3");
        assert_eq!(pushed.retry_at, None, "an answer didn't end the backoff");
        assert!(
            pushed.read(&herdr, &ledger).is_none(),
            "the push was read already"
        );
    }

    #[test]
    fn a_failed_pass_keeps_its_push_and_its_panes_subscribed() {
        use crate::herdr::events::Subscription;
        use crate::herdr::fake::{FakeHerdr, FakeSubscriber, Which};
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        let desk = Desk::new().with_member("ann");
        let herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), None, "w1:p3");
        herdr.set_status("ann", AgentStatus::Working);
        let subscriber = FakeSubscriber::default();
        let watch = crate::tui::watcher::watch(subscriber.clone());
        let (stop, failed_passes) = (AtomicBool::new(false), AtomicUsize::new(0));
        let until = |what: &dyn Fn() -> bool| {
            let given_up = Instant::now() + Duration::from_secs(10);
            while !what() {
                assert!(Instant::now() < given_up, "timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let shows = |state: &str| {
            let snapshot = desk.log.snapshot("alpha");
            snapshot.is_ok_and(|s| s.state["panes"]["ann"] == state)
        };
        let subscribed = || {
            let status = Subscription::AgentStatusChanged("w1:p3".into());
            subscriber.open().contains(&vec![status])
        };
        let ledger = desk.dir.path().join("ledger.json");

        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let _stops_the_mirror = StopOnDrop(&stop);
                until(&|| shows("working") && subscribed());
                std::thread::sleep(Duration::from_millis(100));
                let kept = std::fs::read(&ledger).unwrap();
                std::fs::write(&ledger, "not json").unwrap();
                herdr.set_status("ann", AgentStatus::Blocked);
                subscriber.push(Which::Lifecycle);
                until(&|| failed_passes.load(Ordering::SeqCst) >= 5);
                std::thread::sleep(Duration::from_millis(50));
                assert!(subscribed(), "a failed pass unsubscribed its panes");
                assert!(!shows("blocked"));
                std::fs::write(&ledger, kept).unwrap();
                until(&|| shows("blocked"));
            });
            run(
                &desk.mirror(),
                &herdr,
                &watch,
                Duration::from_millis(10),
                &stop,
                &|pass| {
                    if pass.published.is_empty() {
                        failed_passes.fetch_add(1, Ordering::SeqCst);
                    }
                },
            );
            watcher.join().unwrap();
        });
    }

    #[test]
    fn a_herd_that_keeps_failing_costs_one_herdr_read_per_push() {
        use crate::herdr::fake::FakeHerdr;

        let mut desk = Desk::new().with_member("ann").with_member("al");
        desk.authority
            .herds()
            .create("beta", DEFINITION, &[], &|| Ok(()))
            .unwrap();
        let bobby = AgentRecord {
            herd: Some("beta".into()),
            ..member("bobby")
        };
        desk.authority.ledger_mut().record(bobby).unwrap();
        let herdr = FakeHerdr::new(&[])
            .with_live_agent(Some("al"), None, "w1:p2")
            .with_live_agent(Some("ann"), None, "w1:p3")
            .with_live_agent(Some("bobby"), None, "w1:p5");
        let sets = |status| ["ann", "bobby"].map(|name| herdr.set_status(name, status));
        let shown = |herd: &str, name: &str| {
            let state = desk.log.snapshot(herd).unwrap().state;
            state["panes"][name].as_str().unwrap().to_string()
        };
        let mirror = desk.mirror();
        let mut pushed = PushedAgents::default();
        let mut passes = |n: u32, push: bool| {
            if push {
                pushed.changed();
            }
            let before = herdr.calls();
            let last = (0..n).map(|_| pass_with_pushes(&mirror, &herdr, &mut pushed));
            let (pass, watched) = last.last().unwrap();
            (herdr.calls() - before, pass.failed.len(), watched)
        };
        let all = ["w1:p2", "w1:p3", "w1:p5"].map(String::from).to_vec();
        sets(AgentStatus::Working);
        assert_eq!(passes(3, false), (1, 0, all.clone()));

        let mailbox = desk.dir.path().join("reports/bobby/mailbox.jsonl");
        std::fs::create_dir_all(&mailbox).unwrap();
        sets(AgentStatus::Blocked);
        assert_eq!(passes(5, true), (1, 1, all));
        assert_eq!(shown("alpha", "ann"), "blocked");
        assert_eq!(shown("beta", "bobby"), "working");

        let ledger = desk.dir.path().join("ledger.json");
        let mut records: Value =
            serde_json::from_str(&std::fs::read_to_string(&ledger).unwrap()).unwrap();
        records["al"]["retired"] = true.into();
        std::fs::write(&ledger, records.to_string()).unwrap();
        let without_al = ["w1:p3", "w1:p5"].map(String::from).to_vec();
        assert_eq!(passes(1, false), (0, 1, without_al.clone()));

        std::fs::remove_dir(&mailbox).unwrap();
        assert_eq!(passes(5, false), (1, 0, without_al));
        assert_eq!(shown("beta", "bobby"), "blocked", "the push was lost");
    }

    fn rewrite_keeping_size_and_time(path: &Path, from: &str, to: &str) {
        let modified = std::fs::metadata(path).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains(from) && from.len() == to.len());
        std::fs::write(path, text.replace(from, to)).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    #[test]
    fn a_mailbox_is_read_again_only_once_its_size_or_time_changes() {
        let desk = Desk::new().with_member("ann");
        let note = |text: &str| Entry::new(std::time::UNIX_EPOCH, Body::Done { text: text.into() });
        desk.authority
            .mailboxes()
            .append("ann", &note("first"))
            .unwrap();
        let mirror = desk.mirror();
        let texts = || {
            assert!(mirror.pass(None).failed.is_empty());
            let state = desk.log.snapshot("alpha").unwrap().state;
            let entries = state["mailboxes"]["ann"].as_array().unwrap().clone();
            entries
                .iter()
                .map(|e| e["text"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(), ["first"]);

        let path = desk.dir.path().join("reports/ann/mailbox.jsonl");
        rewrite_keeping_size_and_time(&path, "first", "FIRST");
        assert_eq!(texts(), ["first"], "an unchanged mailbox was read again");

        desk.authority
            .mailboxes()
            .append("ann", &note("second"))
            .unwrap();
        assert_eq!(texts(), ["FIRST", "second"]);
    }

    const URL: &str = "https://cloud.example:443";

    /// A machine joined to `URL` as `laptop`, with herd `alpha` and an owner's config.
    struct Laptop {
        dir: tempfile::TempDir,
        authority: EmbeddedAuthority,
        log: InProcessLog,
    }

    impl Laptop {
        fn sharing(shared: &str) -> Laptop {
            let dir = tempfile::tempdir().unwrap();
            let laptop = Laptop {
                authority: EmbeddedAuthority::at(dir.path()),
                log: InProcessLog::new(crate::herd_state::fold),
                dir,
            };
            laptop.define("alpha");
            laptop.share(shared);
            laptop
        }

        fn share(&self, shared: &str) {
            let config = format!("authority = \"{URL}\"\nhost = \"laptop\"\n[shared]\n{shared}\n");
            std::fs::write(self.dir.path().join("config.toml"), config).unwrap();
        }

        fn define(&self, herd: &str) {
            let created = (self.authority.herds()).create(herd, DEFINITION, &[], &|| Ok(()));
            created.unwrap();
        }

        fn record(&self, record: Value) {
            let mut base = serde_json::to_value(member("x")).unwrap();
            for (key, value) in record.as_object().unwrap() {
                base[key] = value.clone();
            }
            let record = serde_json::from_value(base).unwrap();
            self.authority.clone().ledger_mut().record(record).unwrap();
        }

        fn say(&self, member: &str, at: &str, text: &str) {
            let at = humantime::parse_rfc3339(at).unwrap();
            let entry = Entry::new(at, Body::Done { text: text.into() });
            self.authority.mailboxes().append(member, &entry).unwrap();
        }

        fn mirror(&self) -> Mirror<'_> {
            self.mirror_to(&self.log)
        }

        fn mirror_to<'a>(&'a self, log: &'a dyn HerdLog) -> Mirror<'a> {
            self.mirror_of(log, None)
        }

        /// One that goes by `[shared]`, or on the old form by the herds `hosted`.
        fn mirror_of<'a>(&'a self, log: &'a dyn HerdLog, hosted: Option<&[&str]>) -> Mirror<'a> {
            let config = self.dir.path().join("config.toml");
            let hosted = hosted.map(|herds| {
                let published = herds.iter().map(|h| h.to_string()).collect();
                Arc::new(Hosting::new(config, URL.into(), published))
            });
            let laptop = Writer::Device("laptop".into());
            Mirror::new(&self.authority, log, self.dir.path(), laptop).sharing(Some(Sharing {
                config_dir: self.dir.path().into(),
                state: self.dir.path().into(),
                url: URL.into(),
                key: [0; 32],
                device: "laptop".into(),
                hosted,
                serving: None,
            }))
        }

        fn state(&self, herd: &str) -> Value {
            self.log.snapshot(herd).unwrap().state
        }

        fn texts(&self, member: &str) -> Vec<String> {
            let mailbox = self.state("alpha")["mailboxes"][member].clone();
            let entries = mailbox.as_array().cloned().unwrap_or_default();
            let text = |e: &Value| e["text"].as_str().unwrap().to_string();
            entries.iter().map(text).collect()
        }
    }

    #[test]
    fn only_herds_listed_and_defined_here_are_published_as_the_table_is_reread() {
        let laptop = Laptop::sharing("alpha = true\nghost = true");
        laptop.define("secret");
        let mirror = laptop.mirror();

        assert_eq!(mirror.pass(None).failed, Vec::<String>::new());
        assert_eq!(laptop.log.herds().unwrap(), ["alpha"]);

        laptop.define("beta");
        laptop.share("alpha = true\nbeta = true");
        mirror.pass(None);
        assert_eq!(laptop.log.herds().unwrap(), ["alpha", "beta"]);
    }

    #[test]
    fn a_log_of_a_herd_no_longer_listed_or_no_longer_defined_is_left_as_it_is() {
        let laptop = Laptop::sharing("alpha = true");
        let mirror = laptop.mirror();
        mirror.pass(None);
        let before = events_in(&laptop.log);

        laptop.share("");
        laptop
            .authority
            .paused()
            .write("alpha", "2026-12-17T10:00:00Z", None)
            .unwrap();
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log), before);

        laptop.share("alpha = true");
        std::fs::remove_file(laptop.dir.path().join("herds/alpha.toml")).unwrap();
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log), before);
    }

    #[test]
    fn nothing_is_published_while_the_config_cant_be_read_or_names_another_authority() {
        for config in [
            "not toml",
            "authority = \"https://other.example:443\"\n[shared]\nalpha = true\n",
        ] {
            let laptop = Laptop::sharing("alpha = true");
            std::fs::write(laptop.dir.path().join("config.toml"), config).unwrap();
            let pass = laptop.mirror().pass(None);
            assert!(
                pass.failed[0].starts_with("nothing is published: "),
                "{:?}",
                pass.failed
            );
            assert_eq!(laptop.log.herds().unwrap(), Vec::<String>::new());
        }
    }

    #[test]
    fn serve_publishes_only_the_herds_shared_and_the_removal_of_one_it_published() {
        let desk = Desk::new();
        let config = desk.dir.path().join("config.toml");
        std::fs::write(&config, "shared_on = \"serve\"\n[shared]\nalpha = true\n").unwrap();
        for herd in ["beta", "gamma"] {
            let created = (desk.authority.herds()).create(herd, DEFINITION, &[], &|| Ok(()));
            created.unwrap();
        }
        let serving = crate::share::Serving::new(desk.dir.path());
        serving.convert(&desk.log).unwrap();
        let sharing = Sharing::served(desk.dir.path(), "desk".into(), Arc::new(serving));
        let home = desk.dir.path();
        let mirror =
            Mirror::new(&desk.authority, &desk.log, home, Writer::Authority).sharing(Some(sharing));

        let pass = mirror.pass(None);
        assert_eq!(pass.failed, Vec::<String>::new());
        assert_eq!(desk.log.herds().unwrap(), ["alpha"]);

        std::fs::write(&config, "shared_on = \"serve\"\n[shared]\n").unwrap();
        std::fs::remove_file(home.join("herds/alpha.toml")).unwrap();
        let pass = mirror.pass(None);
        assert_eq!(pass.failed, Vec::<String>::new());
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert!(state["herd"].is_null(), "{state}");
        assert_eq!(desk.log.herds().unwrap(), ["alpha"]);
    }

    #[test]
    fn serve_takes_over_a_name_a_device_gave_up_without_a_failed_pass() {
        let desk = Desk::new();
        let home = desk.dir.path();
        std::fs::write(
            home.join("config.toml"),
            "shared_on = \"serve\"\n[shared]\n",
        )
        .unwrap();
        desk.log
            .append(
                "beta",
                "laptop-adopt-1",
                serde_json::json!({"kind": "herd.defined", "definition": "", "prompts": {}}),
            )
            .unwrap();
        let serving = crate::share::Serving::new(home);
        serving.convert(&desk.log).unwrap();
        let sharing = Sharing::served(home, "desk".into(), Arc::new(serving));
        let mirror =
            Mirror::new(&desk.authority, &desk.log, home, Writer::Authority).sharing(Some(sharing));
        assert_eq!(mirror.pass(None).failed, Vec::<String>::new());
        desk.log
            .append(
                "beta",
                "laptop-sync-2",
                serde_json::json!({"kind": "herd.removed"}),
            )
            .unwrap();
        desk.authority
            .herds()
            .create("beta", DEFINITION, &[], &|| Ok(()))
            .unwrap();
        std::fs::write(
            home.join("config.toml"),
            "shared_on = \"serve\"\n[shared]\nbeta = true\n",
        )
        .unwrap();
        let fails: Vec<_> = (0..3).map(|_| mirror.pass(None).failed).collect();
        assert_eq!(fails, vec![Vec::<String>::new(); 3]);
    }

    #[test]
    fn a_shared_name_another_device_publishes_is_left_to_it_until_it_removes_the_herd() {
        let laptop = Laptop::sharing("alpha = true");
        let theirs =
            json!({"kind": "herd.defined", "definition": "repo = \"/theirs\"\n", "prompts": {}});
        laptop.log.append("alpha", "tower-adopt-1", theirs).unwrap();
        let mirror = laptop.mirror();

        let pass = mirror.pass(None);
        assert!(
            pass.failed[0].contains("tower publishes a herd of that name"),
            "{:?}",
            pass.failed
        );
        assert_eq!(events_in(&laptop.log).len(), 1);

        laptop
            .log
            .append("alpha", "tower-sync-2", json!({"kind": "herd.removed"}))
            .unwrap();
        assert_eq!(mirror.pass(None).failed, Vec::<String>::new());
        assert_eq!(laptop.state("alpha")["herd"]["definition"], DEFINITION);
    }

    #[test]
    fn a_first_publish_leaves_out_what_had_ended_before_the_share_and_true_leaves_out_nothing() {
        let shared_at = "2026-12-20T00:00:00Z";
        for (entry, whole) in [
            (format!("alpha = \"{shared_at}\""), false),
            ("alpha = true".into(), true),
        ] {
            let laptop = Laptop::sharing(&entry);
            laptop.record(
                json!({"name": "old", "retired": true, "retired_at": "2026-12-19T00:00:00Z"}),
            );
            laptop.record(json!({"name": "undated", "retired": true}));
            laptop.record(
                json!({"name": "late", "retired": true, "retired_at": "2026-12-21T00:00:00Z"}),
            );
            laptop.record(json!({"name": "live"}));
            for name in ["old", "undated", "late", "live"] {
                laptop.say(name, "2026-12-18T00:00:00Z", "early");
                laptop
                    .authority
                    .mailboxes()
                    .marks()
                    .write(name, "blocked", "yes")
                    .unwrap();
            }
            for (head, ended) in [("a", "2026-12-19T00:00:00Z"), ("b", "2026-12-20T00:00:01Z")] {
                let run = GateRun {
                    member: None,
                    head: head.into(),
                    base: "origin/main".into(),
                    base_sha: "c".into(),
                    queued: None,
                    started: "2026-12-18T00:00:00Z".into(),
                    ended: ended.into(),
                    outcome: Outcome::Pass,
                };
                laptop.authority.gates().record("alpha", &run).unwrap();
            }

            assert_eq!(laptop.mirror().pass(None).failed, Vec::<String>::new());

            let state = laptop.state("alpha");
            let keys = |store: &str| -> Vec<String> {
                state[store].as_object().unwrap().keys().cloned().collect()
            };
            let up: &[&str] = match whole {
                true => &["late", "live", "old", "undated"],
                false => &["late", "live"],
            };
            assert_eq!(keys("ledger"), up, "{entry}");
            assert_eq!(keys("mailboxes"), up, "{entry}");
            assert_eq!(keys("marks"), up, "{entry}");
            let heads: Vec<&str> = state["gates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|run| run["head"].as_str().unwrap())
                .collect();
            assert_eq!(heads, if whole { vec!["a", "b"] } else { vec!["b"] });
        }
    }

    #[test]
    fn a_mailbox_published_before_and_since_cut_is_not_sent_again_once_its_herd_is_shared() {
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "x", "created": "2026-12-12T00:00:00Z"}));
        laptop.say("x", "2026-12-10T00:00:00Z", "before its run");
        for n in 0..510 {
            laptop.say("x", "2026-12-13T00:00:00Z", &n.to_string());
        }
        let device = Writer::Device("laptop".into());
        let every = Mirror::new(&laptop.authority, &laptop.log, laptop.dir.path(), device);
        assert_eq!(every.pass(None).failed, Vec::<String>::new());
        let before = events_in(&laptop.log).len();

        laptop.mirror().pass(None);
        assert_eq!(events_in(&laptop.log).len(), before);
        laptop.say("x", "2026-12-14T00:00:00Z", "one more");
        laptop.mirror().pass(None);
        assert_eq!(events_in(&laptop.log).len(), before + 1);
    }

    #[test]
    fn a_reused_name_sends_no_run_from_before_the_share_nor_a_private_herds() {
        let laptop = Laptop::sharing("alpha = \"2026-12-20T00:00:00Z\"");
        laptop.record(json!({
            "name": "x", "herd": "secret", "created": "2026-12-10T00:00:00Z",
            "retired": true, "retired_at": "2026-12-11T00:00:00Z",
        }));
        laptop.say("x", "2026-12-10T10:00:00Z", "secret work");
        laptop.record(json!({
            "name": "x", "created": "2026-12-12T00:00:00Z",
            "retired": true, "retired_at": "2026-12-13T00:00:00Z",
        }));
        laptop.say("x", "2026-12-12T10:00:00Z", "before the share");
        laptop.record(json!({"name": "x", "created": "2026-12-21T00:00:00Z"}));
        laptop.say("x", "2026-12-21T10:00:00Z", "shared work");
        let mirror = laptop.mirror();

        mirror.pass(None);

        assert_eq!(laptop.texts("x"), ["shared work"]);
        assert!(
            laptop.state("alpha")["ledger"]["x"]
                .get("earlier")
                .is_none()
        );
        let sent = format!("{:?}", events_in(&laptop.log));
        assert!(!sent.contains("secret"), "{sent}");

        // Its next life goes up with this one, whose record is an earlier run by then.
        laptop.record(json!({
            "name": "x", "created": "2026-12-21T00:00:00Z",
            "retired": true, "retired_at": "2026-12-22T00:00:00Z",
        }));
        laptop.record(json!({"name": "x", "created": "2026-12-23T00:00:00Z"}));
        laptop.say("x", "2026-12-23T10:00:00Z", "again");
        let before = events_in(&laptop.log).len();
        mirror.pass(None);
        assert_eq!(laptop.texts("x"), ["shared work", "again"]);
        let earlier = laptop.state("alpha")["ledger"]["x"]["earlier"].clone();
        assert_eq!(earlier.as_array().unwrap().len(), 1, "{earlier}");
        assert_eq!(events_in(&laptop.log).len(), before + 2);
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log).len(), before + 2);
    }

    #[test]
    fn a_run_begun_and_ended_while_its_herd_was_private_stays_here_though_its_name_was_up() {
        let laptop = Laptop::sharing("alpha = true");
        let first = json!({"name": "y", "created": "2026-12-10T00:00:00Z"});
        laptop.record(first.clone());
        laptop.say("y", "2026-12-10T10:00:00Z", "shared work");
        let mirror = laptop.mirror();
        mirror.pass(None);

        laptop.share("");
        let mut ended = first;
        ended["retired"] = true.into();
        ended["retired_at"] = "2026-12-12T00:00:00Z".into();
        laptop.record(ended);
        laptop.record(json!({
            "name": "y", "created": "2026-12-13T00:00:00Z", "prompt": "secret plan",
            "retired": true, "retired_at": "2026-12-14T00:00:00Z",
        }));
        laptop.say("y", "2026-12-13T10:00:00Z", "secret work");
        laptop.share("alpha = \"2026-12-20T00:00:00Z\"");
        assert_eq!(mirror.pass(None).failed, Vec::<String>::new());

        assert_eq!(laptop.texts("y"), ["shared work"]);
        let up = laptop.state("alpha")["ledger"]["y"].clone();
        assert_eq!(up["created"], "2026-12-10T00:00:00Z");
        assert_eq!(up["retired_at"], "2026-12-12T00:00:00Z");
        let events = events_in(&laptop.log);
        assert!(!format!("{events:?}").contains("secret"), "{events:?}");
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log).len(), events.len());

        // Its next life goes up, with the one before it still left out.
        laptop.record(json!({"name": "y", "created": "2026-12-21T00:00:00Z"}));
        laptop.say("y", "2026-12-21T10:00:00Z", "again");
        mirror.pass(None);
        assert_eq!(laptop.texts("y"), ["shared work", "again"]);
        let events = events_in(&laptop.log);
        assert!(!format!("{events:?}").contains("secret"), "{events:?}");
        let earlier = laptop.state("alpha")["ledger"]["y"]["earlier"].clone();
        assert_eq!(earlier.as_array().unwrap().len(), 1, "{earlier}");
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log).len(), events.len());
    }

    #[test]
    fn a_member_already_up_that_ended_while_its_herd_was_private_adds_only_its_retirement() {
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "x", "created": "2026-12-10T00:00:00Z"}));
        for n in 0..510 {
            laptop.say("x", "2026-12-10T10:00:00Z", &n.to_string());
        }
        let mirror = laptop.mirror();
        mirror.pass(None);
        let before = events_in(&laptop.log).len();

        laptop.share("");
        for n in 0..5 {
            laptop.say("x", "2026-12-11T10:00:00Z", &format!("secret {n}"));
        }
        let marks = laptop.authority.mailboxes().marks();
        marks.write("x", "blocked", "secret").unwrap();
        laptop.record(json!({
            "name": "x", "created": "2026-12-10T00:00:00Z", "prompt": "secret",
            "retired": true, "retired_at": "2026-12-12T00:00:00Z",
        }));
        laptop.share("alpha = \"2026-12-20T00:00:00Z\"");
        mirror.pass(None);
        let events = events_in(&laptop.log);
        assert_eq!(kinds(&events[before..]), ["ledger.member_set"]);
        assert!(!format!("{events:?}").contains("secret"));
        assert_eq!(laptop.state("alpha")["ledger"]["x"]["retired"], true);

        // The log dropped its oldest entries, so the ones left out can't be told by their count.
        laptop.record(json!({"name": "x", "created": "2026-12-21T00:00:00Z"}));
        for text in ["again", "and again"] {
            laptop.say("x", "2026-12-21T10:00:00Z", text);
            let before = events_in(&laptop.log).len();
            mirror.pass(None);
            let sent = events_in(&laptop.log).split_off(before);
            let entries = sent.iter().map(|(_, body)| &body["entry"]);
            let entries: Vec<&Value> = entries.filter(|entry| !entry.is_null()).collect();
            assert_eq!(entries.len(), 1, "{sent:?}");
            assert_eq!(entries[0]["text"], text);
        }
        let settled = events_in(&laptop.log).len();
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log).len(), settled);
    }

    #[test]
    fn a_config_that_cant_be_read_or_lists_a_herd_no_more_stops_the_next_event() {
        for (then, up) in [
            ("not toml".to_string(), vec!["alpha"]),
            (
                format!("authority = \"{URL}\"\n[shared]\nbeta = true\n"),
                vec!["alpha", "beta"],
            ),
        ] {
            let laptop = Laptop::sharing("alpha = true\nbeta = true");
            laptop.define("beta");
            laptop.record(json!({"name": "x"}));
            let config = laptop.dir.path().join("config.toml");
            let log = crate::test_fakes::ToldLog {
                inner: &laptop.log,
                appended: Box::new(|herd, _| {
                    if herd == "alpha" {
                        std::fs::write(&config, &then).unwrap();
                    }
                }),
                asked: Box::new(|_| {}),
            };

            laptop.mirror_to(&log).pass(None);

            assert_eq!(laptop.log.herds().unwrap(), up);
            assert_eq!(kinds(&events_in(&laptop.log)), ["herd.defined"]);
        }
    }

    #[test]
    fn on_the_old_form_only_what_was_published_is_until_the_config_says_otherwise() {
        let laptop = Laptop::sharing("alpha = true");
        laptop.define("beta");
        let config = laptop.dir.path().join("config.toml");
        let old_form = format!("[authority]\nurl = \"{URL}\"\n");
        std::fs::write(&config, &old_form).unwrap();
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        laptop
            .log
            .append("alpha", "laptop-adopt-1", defined)
            .unwrap();
        let mirror = laptop.mirror_of(&laptop.log, Some(&["alpha"]));
        let pass = mirror.pass(None);
        assert_eq!((pass.over, pass.published.len()), (false, 1));
        assert_eq!(pass.failed, Vec::<String>::new());
        assert_eq!(laptop.log.herds().unwrap(), ["alpha"]);

        laptop.define("gamma");
        std::fs::write(&config, "not toml").unwrap();
        let pass = mirror.pass(None);
        assert!(!pass.over && pass.failed[0].starts_with("nothing is published: "));
        laptop.share("alpha = true");
        assert!(mirror.pass(None).over);
        assert_eq!(laptop.log.herds().unwrap(), ["alpha"]);
    }

    #[test]
    fn on_the_old_form_a_listed_herd_the_log_says_was_removed_is_taken_off_and_never_published() {
        let laptop = Laptop::sharing("alpha = true");
        let config = laptop.dir.path().join("config.toml");
        std::fs::write(&config, format!("[authority]\nurl = \"{URL}\"\n")).unwrap();
        for body in [
            json!({"kind": "herd.defined", "definition": "", "prompts": {}}),
            json!({"kind": "herd.removed"}),
        ] {
            let id = format!("laptop-{}", body["kind"]);
            laptop.log.append("alpha", &id, body).unwrap();
        }
        let mirror = laptop.mirror_of(&laptop.log, Some(&["alpha"]));

        let first = mirror.pass(None);
        let second = mirror.pass(None);

        assert_eq!((first.published, first.failed), (vec![], vec![]));
        assert_eq!(second.shared, Some(BTreeSet::new()));
        assert_eq!(events_in(&laptop.log).len(), 2);
    }

    #[test]
    fn a_herds_pause_is_published_before_its_members() {
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "live"}));
        laptop
            .authority
            .paused()
            .write("alpha", "2026-12-17T10:00:00Z", None)
            .unwrap();
        laptop.mirror().pass(None);
        let events = events_in(&laptop.log);
        assert_eq!(
            kinds(&events),
            ["herd.defined", "paused.set", "ledger.member_set"]
        );
    }

    #[test]
    fn publishing_one_herd_waits_out_rate_limits_and_retries_what_got_no_answer() {
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "live"}));
        let limited = LogError::RateLimited {
            write_id: String::new(),
            retry_after_ms: 1,
        };
        let log = crate::test_fakes::RefusingLog::folding(
            crate::herd_state::fold,
            [
                limited.clone(),
                LogError::Transport("reset".into()),
                limited,
            ],
        );
        let device = Writer::Device("laptop".into());
        let mirror = Mirror::new(&laptop.authority, &log, laptop.dir.path(), device);

        mirror.publish("alpha", Share::Whole, None, 3).unwrap();

        let state = log.inner.snapshot("alpha").unwrap().state;
        assert_eq!(state["ledger"]["live"]["name"], "live");
        assert_eq!(log.tried_ids().first().unwrap(), "laptop-adopt-1");
    }

    /// So a watch elsewhere can tell when it is over (D563).
    #[test]
    fn all_of_a_first_publish_is_named_so_however_many_passes_of_the_host_it_takes() {
        for refused in [None, Some(0), Some(1), Some(33), Some(40)] {
            let laptop = Laptop::sharing("alpha = true");
            laptop.record(json!({"name": "live"}));
            let say = |n: usize| laptop.say("live", &format!("2026-12-17T10:00:{n:02}Z"), "did it");
            (0..50).for_each(say);
            let far = crate::test_fakes::FarLog::refusing(refused, &crate::test_fakes::too_fast());
            let host = laptop.mirror_to(&far);
            let pass_until_up = || {
                let count = || far.inner.inner.snapshot("alpha").map_or(0, |s| s.cursor);
                let (mut passes, mut before) = (1, u64::MAX);
                while !host.pass(None).failed.is_empty() || before != count() {
                    (before, passes) = (count(), passes + 1);
                    assert!(passes < 20, "{refused:?}");
                }
                passes
            };

            assert!(pass_until_up() > 3, "{refused:?}");
            let first = events_in(&far.inner.inner);
            assert!(first.len() >= 52, "{refused:?}");
            for (id, _) in &first {
                assert!(super::super::requests::adopts(id), "{refused:?}: {id}");
            }

            say(50);
            pass_until_up();
            let all = events_in(&far.inner.inner);
            assert_eq!(all.len(), first.len() + 1, "{refused:?}");
            let (id, _) = all.last().unwrap();
            assert!(id.starts_with("laptop-sync-"), "{refused:?}: {id}");
        }
    }

    #[test]
    fn publishing_one_herd_gives_up_at_once_on_a_refusal_having_sent_nothing() {
        let laptop = Laptop::sharing("alpha = true");
        let refused = LogError::QuotaExceeded {
            write_id: "w".into(),
            message: "20 herds".into(),
        };
        let log = crate::test_fakes::RefusingLog::folding(crate::herd_state::fold, [refused]);
        let device = Writer::Device("laptop".into());
        let mirror = Mirror::new(&laptop.authority, &log, laptop.dir.path(), device);

        let error = mirror.publish("alpha", Share::Whole, None, 3).unwrap_err();

        assert!(format!("{error:#}").contains("20 herds"), "{error:#}");
        assert!(!mirror.may_have_sent());
        assert_eq!(log.tried_ids().len(), 1);
    }

    #[test]
    fn a_removed_herd_is_published_removed_unless_another_publishes_it() {
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "live"}));
        let mirror = laptop.mirror();
        mirror.pass(None);
        mirror.publish_removed("alpha", 3).unwrap();
        let events = events_in(&laptop.log);
        assert_eq!(
            kinds(&events[events.len() - 2..]),
            ["herd.removed", "ledger.member_removed"]
        );
        mirror.publish_removed("alpha", 3).unwrap();
        assert_eq!(events_in(&laptop.log).len(), events.len());

        let theirs =
            json!({"kind": "herd.defined", "definition": "repo = \"/t\"\n", "prompts": {}});
        laptop.log.append("beta", "tower-adopt-1", theirs).unwrap();
        mirror.publish_removed("beta", 3).unwrap();
        assert_eq!(laptop.log.read_after("beta", 0).unwrap().len(), 1);
    }

    #[test]
    fn a_removal_stopped_after_its_first_event_sends_the_rest() {
        let limited = LogError::RateLimited {
            write_id: String::new(),
            retry_after_ms: 1,
        };
        // (what stops it, tries a run has, whether the first run finishes it)
        for (stopped_by, tries, first_finishes) in [
            (limited, 1, true),
            (LogError::Transport("reset".into()), 3, true),
            (LogError::Transport("reset".into()), 1, false),
        ] {
            let laptop = Laptop::sharing("alpha = true");
            laptop.record(json!({"name": "live"}));
            laptop.say("live", "2026-12-17T10:00:00Z", "hello");
            let pauses = laptop.authority.paused();
            pauses.write("alpha", "2026-12-17T10:00:00Z", None).unwrap();
            let log = crate::test_fakes::RefusingLog::folding(crate::herd_state::fold, []);
            let device = Writer::Device("laptop".into());
            let mirror = Mirror::new(&laptop.authority, &log, laptop.dir.path(), device);
            mirror.publish("alpha", Share::Whole, None, 3).unwrap();
            let state = || log.inner.snapshot("alpha").unwrap().state;
            assert!(!state()["mailboxes"]["live"].is_null());
            let why = format!("{stopped_by:?}, {tries} tries");

            log.refuse_after(1, stopped_by);
            let first = mirror.publish_removed("alpha", tries);
            assert_eq!(first.is_ok(), first_finishes, "{why}: {first:?}");
            assert!(state()["herd"].is_null(), "{why}");
            if !first_finishes {
                assert!(!state()["ledger"]["live"].is_null(), "{why}");
                mirror.publish_removed("alpha", tries).unwrap();
            }

            let left = state();
            for store in ["ledger", "mailboxes"] {
                assert_eq!(left[store], json!({}), "{why}: {store}");
            }
            assert!(left["paused"].is_null(), "{why}");
            let sent = log.tried_ids().len();
            mirror.publish_removed("alpha", tries).unwrap();
            assert_eq!(log.tried_ids().len(), sent, "{why}");
        }
    }

    #[test]
    fn a_removal_another_device_left_partway_is_left_to_it() {
        let laptop = Laptop::sharing("alpha = true");
        for (n, body) in [
            json!({"kind": "herd.defined", "definition": "", "prompts": {}}),
            json!({"kind": "ledger.member_set", "member": "theirs", "record": {"name": "theirs"}}),
            json!({"kind": "herd.removed"}),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("tower-sync-{}", n + 1);
            laptop.log.append("alpha", &id, body).unwrap();
        }
        laptop.mirror().publish_removed("alpha", 1).unwrap();
        assert_eq!(events_in(&laptop.log).len(), 3);
    }

    #[test]
    fn a_log_that_dropped_all_a_member_said_before_its_herd_was_private_gets_all_its_next_run_says()
    {
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "x", "created": "2026-12-10T00:00:00Z"}));
        // Larger than the log keeps of a member, so it is dropped at once.
        let large = "y".repeat(256 * 1024);
        for _ in 0..2 {
            laptop.say("x", "2026-12-10T10:00:00Z", &large);
        }
        let mirror = laptop.mirror();
        mirror.pass(None);
        assert_eq!(laptop.texts("x"), Vec::<String>::new());

        laptop.share("");
        laptop.record(json!({
            "name": "x", "created": "2026-12-10T00:00:00Z",
            "retired": true, "retired_at": "2026-12-12T00:00:00Z",
        }));
        laptop.share("alpha = \"2026-12-20T00:00:00Z\"");
        laptop.record(json!({"name": "x", "created": "2026-12-21T00:00:00Z"}));
        for text in ["first", "second", "third"] {
            laptop.say("x", "2026-12-21T10:00:00Z", text);
        }
        mirror.pass(None);
        assert_eq!(laptop.texts("x"), ["first", "second", "third"]);

        // One it drops too isn't sent at each pass.
        laptop.say("x", "2026-12-21T11:00:00Z", &large);
        mirror.pass(None);
        assert_eq!(laptop.texts("x"), Vec::<String>::new());
        let settled = events_in(&laptop.log).len();
        mirror.pass(None);
        assert_eq!(events_in(&laptop.log).len(), settled);
        laptop.say("x", "2026-12-21T12:00:00Z", "last");
        mirror.pass(None);
        assert_eq!(laptop.texts("x"), ["last"]);
    }

    #[test]
    fn a_pass_sends_only_so_much_of_a_herd_far_behind_and_later_ones_send_the_rest_in_order() {
        let laptop = Laptop::sharing("alpha = true\nbeta = true");
        laptop.define("beta");
        laptop.record(json!({"name": "live"}));
        let said: Vec<String> = (0..45).map(|n| n.to_string()).collect();
        for text in &said {
            laptop.say("live", "2026-12-17T10:00:00Z", text);
        }
        let mirror = laptop.mirror();

        for (sent, behind) in [(20, true), (40, true), (47, false), (47, false)] {
            let pass = mirror.pass(None);
            assert_eq!(pass.failed, Vec::<String>::new());
            assert_eq!(events_in(&laptop.log).len(), sent);
            assert_eq!(pass.behind.contains_key("alpha"), behind, "{sent}");
            assert_eq!(pass.panes.contains_key("alpha"), !behind, "{sent}");
            assert!(pass.panes.contains_key("beta"));
            let published: Vec<&str> = pass.published.iter().map(|p| &*p.herd).collect();
            assert_eq!(published, ["alpha", "beta"]);
        }
        assert_eq!(laptop.texts("live"), said);
    }

    #[test]
    fn a_push_during_a_pass_that_sent_only_some_of_a_herd_is_applied_once_it_sent_the_rest() {
        use crate::herdr::fake::FakeHerdr;
        let laptop = Laptop::sharing("alpha = true");
        laptop.record(json!({"name": "ann", "pane_id": "w1:p3"}));
        for n in 0..25 {
            laptop.say("ann", "2026-12-17T10:00:00Z", &n.to_string());
        }
        let herdr = FakeHerdr::new(&[]).with_live_agent(Some("ann"), None, "w1:p3");
        herdr.set_status("ann", AgentStatus::Working);
        let mirror = laptop.mirror();
        let mut pushed = PushedAgents::default();
        for pass in 1..=3 {
            let (_, watched) = pass_with_pushes(&mirror, &herdr, &mut pushed);
            assert_eq!(watched, ["w1:p3"], "pass {pass}");
        }
        assert_eq!(laptop.state("alpha")["panes"]["ann"], "working");
    }

    #[test]
    fn what_got_no_answer_is_sent_again_under_its_id_unless_another_sent_it_meanwhile() {
        for sent_meanwhile in [false, true] {
            let laptop = Laptop::sharing("alpha = true");
            laptop.record(json!({"name": "live"}));
            let log = crate::test_fakes::RefusingLog::folding(crate::herd_state::fold, []);
            log.refuse_after(1, LogError::Transport("reset".into()));
            let mirror = laptop.mirror_to(&log);
            assert_eq!(mirror.pass(None).failed.len(), 1);
            assert_eq!(log.tried_ids(), ["laptop-adopt-1", "laptop-adopt-2"]);

            if sent_meanwhile {
                laptop.mirror_to(&log).pass(None);
            }
            assert_eq!(mirror.pass(None).failed, Vec::<String>::new());

            let again = match sent_meanwhile {
                true => "laptop-sync-2",
                false => "laptop-adopt-2",
            };
            assert_eq!(log.tried_ids()[2..], [again]);
        }
    }

    #[test]
    fn an_event_that_lands_past_a_refused_one_leaves_the_state_right_and_stops_nothing() {
        for host_begun_again in [false, true] {
            let laptop = Laptop::sharing("alpha = true");
            laptop.record(json!({"name": "live"}));
            let far = crate::test_fakes::FarLog::new(100.0);
            let mut mirror = laptop.mirror_to(&far);
            assert_eq!(mirror.pass(None).failed, Vec::<String>::new());
            let said: Vec<String> = (0..10).map(|n| n.to_string()).collect();
            for text in &said {
                laptop.say("live", "2026-12-17T10:00:00Z", text);
            }
            // The fifth event, with seven behind it.
            far.refuse_later(4);

            assert_eq!(mirror.pass(None).failed.len(), 1);
            assert_eq!(far.inner.inner.snapshot("alpha").unwrap().cursor, 11);
            if host_begun_again {
                mirror = laptop.mirror_to(&far);
                // The first write ID it tries is the last event's.
                assert_eq!(mirror.pass(None).failed.len(), 1);
            }
            assert_eq!(mirror.pass(None).failed, Vec::<String>::new());

            let held = far.inner.inner.snapshot("alpha").unwrap();
            let entries = held.state["mailboxes"]["live"].as_array().unwrap();
            let texts = entries.iter().map(|entry| entry["text"].as_str().unwrap());
            assert_eq!(texts.collect::<Vec<_>>(), said);
            assert_eq!(mirror.pass(None).failed, Vec::<String>::new());
            let after = far.inner.inner.snapshot("alpha").unwrap().cursor;
            assert_eq!(after, held.cursor, "more was sent with nothing new");

            for n in 10..13 {
                laptop.say("live", "2026-12-17T10:00:00Z", &n.to_string());
                assert_eq!(mirror.pass(None).failed, Vec::<String>::new(), "{n}");
            }
        }
    }
}
