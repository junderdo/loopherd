//! The host loop: runs the requests sent to this machine's herds and
//! publishes its state files and herdr panes to their logs, as one writer
//! (D328). On a machine joined to an authority, it also sends the writes of its
//! own members of followed herds.

#[cfg(test)]
mod both_jobs;
pub mod mirror;
pub mod outbox;
pub mod pace;
pub mod requests;
#[cfg(all(test, unix))]
mod shared_answers;
mod shepherd_work;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};

use crate::authority::{Authority, EmbeddedAuthority};
use crate::herd::Paths;
use crate::herd_log::{FollowStop, HerdLog};
use crate::herdr::Agent;
use crate::joined::{Dirs, Follows, JoinedAuthority, Members, Place};
use crate::lock::{self, Lock};
use crate::share::Sharing;
use crate::tui::watcher::{Signal, Watch};
use crate::watch::loop_checks;
use mirror::{Loops, Mirror, Pass, Published, PushedAgents};
use outbox::{Outbox, QueuePass};
use requests::{Desk, Requests, Writer};
use shepherd_work::ShepherdWork;

/// How often the publisher reads the state files, which nothing announces a change to.
const MIRROR_POLL: Duration = Duration::from_secs(1);

pub struct HostLoop<'a> {
    /// The authority whose herd logs this host answers and publishes to.
    pub log: &'a dyn HerdLog,
    /// Follows a herd's log as this device, its host; while one is open, the
    /// authority takes requests to the herds this device publishes. `None`
    /// for `serve`, which is always connected to its own log.
    pub hosting: Option<Arc<Follows>>,
    /// Who this host answers and publishes as.
    pub label: Writer,
    /// This machine's stores, herdr and credentials: requests run with them, and the publisher reads them.
    pub desk: Desk<'a>,
    /// herdr's pushes; the publisher asks herdr for pane states after one,
    /// and now and again while a shepherd works on a message.
    pub watch: Watch,
    /// Where the runner keeps each herd's place between runs; `None` rereads every log from its start.
    pub places: Option<PathBuf>,
    pub request_poll: Duration,
    /// The herds this machine shares, the only ones answered and published;
    /// `None` is every one. Unless for its own `serve`, the loop ends once it
    /// shares none, or once [`Sharing::over`].
    pub sharing: Option<Sharing>,
}

impl HostLoop<'_> {
    /// Runs requests and publishes until `stop` is set. The two run apart,
    /// so a long `feed` never holds up the panes; a request running when the
    /// stop comes finishes and is answered first. If either panics, the other
    /// stops and the panic goes on, so no client waits on a loop half dead.
    /// The herds' loops are checked in a third thread, whose running command a stop kills.
    pub fn run(&self, stop: Arc<AtomicBool>) {
        let mut requests = Requests::new(self.label.clone(), self.places.clone())
            .stopping(stop.clone())
            .sharing(self.sharing.clone());
        let (log, desk, poll) = (self.log, &self.desk, self.request_poll);
        let mirror = Mirror::new(&desk.authority, log, &desk.paths.home, self.label.clone())
            .sharing(self.sharing.clone());
        let (herds, published) = mpsc::channel();
        let loops = Arc::new(Loops::default());
        let shepherds = ShepherdWork::new(Box::new(|herd, agents| {
            shepherd_work::look(&desk.authority, desk.herdr, desk.procs, herd, agents)
        }));
        let mirror = mirror.telling(loops.clone()).with_shepherds(shepherds);
        let checks = check_loops(desk, loops, published, stop.clone());
        let followed = Following::default();
        let _stop_following = followed.stopping();
        let passed = |pass: Pass| {
            if pass.over {
                stop.store(true, Ordering::SeqCst);
                return;
            }
            if let Some(shared) = &pass.shared {
                followed.close_all_but(|herd| shared.contains(herd));
                let serves = self.sharing.as_ref().is_some_and(|s| s.serving.is_some());
                if shared.is_empty() && !serves {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            let published = pass.published.iter().map(|p| p.herd.clone());
            let _ = herds.send(published.collect());
            if let Some(hosting) = &self.hosting {
                followed.open(pass.published, hosting, poll);
            }
        };
        let ran = std::thread::scope(|scope| {
            let runner = std::thread::Builder::new()
                .name("requests".into())
                .spawn_scoped(scope, || {
                    let ran = catch_unwind(AssertUnwindSafe(|| {
                        while !stop.load(Ordering::SeqCst) {
                            for failure in requests.pass(log, desk) {
                                eprintln!("loopherd: {failure}");
                            }
                            std::thread::sleep(poll);
                        }
                    }));
                    stop.store(true, Ordering::SeqCst);
                    ran
                })
                .expect("start the requests thread");
            let published = catch_unwind(AssertUnwindSafe(|| {
                mirror::run(
                    &mirror,
                    desk.herdr,
                    &self.watch,
                    MIRROR_POLL,
                    &stop,
                    &passed,
                )
            }));
            stop.store(true, Ordering::SeqCst);
            let ran = runner.join().and_then(|ran| ran);
            published.and(ran)
        });
        // Without its sender the thread ends once its command is killed.
        drop(herds);
        if let Some(checks) = checks {
            let _ = checks.join();
        }
        if let Err(panic) = ran {
            resume_unwind(panic);
        }
    }
}

/// Checks the loop of each herd last heard on `published`, once every
/// [`loop_checks::EVERY`], and keeps what it found in `loops`. The thread owns
/// what it reads, and ends once `stop` is set, killing the command it runs, or
/// `published` closes; a failure is told once until it changes.
fn check_loops(
    desk: &Desk,
    loops: Arc<Loops>,
    published: mpsc::Receiver<BTreeSet<String>>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    let (authority, paths) = (desk.authority.clone(), desk.paths.clone());
    let mut told: BTreeMap<String, Option<String>> = BTreeMap::new();
    let checks = move || {
        crate::shell::stop_commands_on(stop.clone());
        let mut next = Instant::now();
        while let Ok(mut herds) = published.recv() {
            while let Ok(newer) = published.try_recv() {
                herds = newer;
            }
            if herds.is_empty() || Instant::now() < next {
                continue;
            }
            for herd in &herds {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let check = AssertUnwindSafe(|| check_loop(&authority, &paths, herd));
                let checked = catch_unwind(check);
                // What it was running was cut short, so it found nothing.
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let checked = checked.unwrap_or_else(|_| bail!("the check panicked"));
                let failure = match &checked {
                    Ok(found) if found.failed.is_empty() => None,
                    Ok(found) => Some(found.failed.join("; ")),
                    Err(e) => Some(format!("{e:#}")),
                };
                let failure = failure.map(|why| {
                    format!("warning: {herd}'s `out of work` and `merged` checks: {why}")
                });
                let last = told.entry(herd.clone()).or_default();
                crate::watch::warn_once(last, failure, &mut |why| eprintln!("loopherd: {why}"));
                let mut loops = loops.lock().unwrap_or_else(PoisonError::into_inner);
                loops.insert(herd.clone(), checked.unwrap_or_default());
            }
            let mut loops = loops.lock().unwrap_or_else(PoisonError::into_inner);
            loops.retain(|herd, _| herds.contains(herd));
            next = Instant::now() + loop_checks::EVERY;
        }
    };
    std::thread::Builder::new()
        .name("loop checks".into())
        .spawn(checks)
        .inspect_err(|e| {
            eprintln!("loopherd: warning: herds' `out of work` and `merged` go unchecked: {e}")
        })
        .ok()
}

fn check_loop(
    authority: &EmbeddedAuthority,
    paths: &Paths,
    herd: &str,
) -> Result<loop_checks::Loop> {
    // One removed here still has a log to publish, and nothing to check.
    if !authority.herds().defines(herd)? {
        return Ok(loop_checks::Loop::default());
    }
    let locks = authority.watch_locks();
    let ground = loop_checks::Ground {
        paths,
        ledger: authority.ledger(),
        paused: authority.paused(),
        lead_starting: &|herd| locks.lead_starting(herd).unwrap_or(false),
    };
    ground.check(herd, crate::worktree::remote_timeout()?)
}

/// One of the jobs of a joined machine's `loopherd host`: publishing its
/// shared herds ([`HostLoop`]), or hosting members of followed ones
/// ([`MembersHost`]).
pub struct Job<'a> {
    /// What it does, as a warning that it failed names it.
    pub does: &'a str,
    /// Runs it until the flag given is set, or until it has nothing to do.
    pub run: &'a (dyn Fn(&Arc<AtomicBool>) -> Result<()> + Sync),
}

/// Runs each of `jobs` on a thread of its own until `stop` is set, looking
/// again every `poll` whether one that ended has more to do. One that fails or
/// panics is begun again after `retry`, and the others go on. It is warned of
/// once, until it has run for longer than that or fails otherwise.
pub fn run_jobs(jobs: &[Job], poll: Duration, retry: Duration, stop: &Arc<AtomicBool>) {
    let wait = |long: Duration| {
        let start = Instant::now();
        while !stop.load(Ordering::SeqCst) && start.elapsed() < long {
            std::thread::sleep(long.min(Duration::from_millis(50)));
        }
    };
    let keep_running = |job: &Job| {
        let mut said = None;
        while !stop.load(Ordering::SeqCst) {
            let begun = Instant::now();
            let ran = catch_unwind(AssertUnwindSafe(|| (job.run)(stop)));
            if begun.elapsed() > retry {
                said = None;
            }
            let ran = ran
                .unwrap_or_else(|panic| bail!("it panicked: {}", requests::panic_message(&*panic)));
            let failure = (ran.err())
                .map(|e| format!("warning: {} failed, and is tried again: {e:#}", job.does));
            let long = if failure.is_some() { retry } else { poll };
            crate::watch::warn_once(&mut said, failure, &mut |why| eprintln!("loopherd: {why}"));
            wait(long);
        }
    };
    std::thread::scope(|scope| {
        for job in jobs {
            scope.spawn(|| keep_running(job));
        }
    });
}

/// The host loop of a machine joined to an authority, for its own members
/// of the authority's herds: it keeps the herds' fold on disk for every
/// other read, runs the requests addressed to this machine, queues its
/// members' pane states, and sends the outbox.
pub struct MembersHost<'a> {
    /// The authority this machine joined.
    pub log: Arc<dyn HerdLog>,
    /// Follows a herd's log as this machine, a host of its members; while
    /// one is open, the authority takes requests addressed to this machine.
    pub hosting: Arc<Follows>,
    /// Tells the authority's places on this machine apart: its pin, or its URL's hash.
    pub key: [u8; 32],
    pub url: &'a str,
    pub dirs: Dirs<'a>,
    /// What requests run with; each pass runs them on this machine's stores as they are then.
    pub desk: Desk<'a>,
    /// Where the runner keeps each herd's place between runs; `None` rereads every log from its start.
    pub places: Option<PathBuf>,
    /// herdr's pushes; pane states are queued only after one.
    pub watch: Watch,
    pub poll: Duration,
}

impl MembersHost<'_> {
    /// Passes every `poll`, and at once on a herdr push, until `stop` is set.
    /// While this machine shares herds and follows none, asks the authority nothing.
    pub fn run(&self, stop: &AtomicBool) {
        let mut fold = JoinedAuthority::new(self.log.clone(), self.dirs.state, &self.key);
        let label = Writer::Device(
            self.desk
                .authority
                .ledger()
                .host()
                .unwrap_or_default()
                .into(),
        );
        let mut requests = Requests::addressed(label, self.places.clone());
        let followed = Following::default();
        let _stop_following = followed.stopping();
        let mut rebased = BTreeSet::new();
        let mut said: Vec<String> = vec![];
        let mut pushed = PushedAgents::default();
        let mut only_shares = false;
        while !stop.load(Ordering::SeqCst) {
            let place = Place::of(self.dirs.state, self.dirs.config, Some(&self.key));
            only_shares = place.only_shares().unwrap_or(only_shares);
            if only_shares {
                followed.close_all_but(|_| false);
                self.watch.show(vec![]);
                while self.watch.signals.try_recv().is_ok() {
                    pushed.changed();
                }
                std::thread::sleep(self.poll);
                continue;
            }
            let agents = pushed.read(self.desk.herdr, self.desk.authority.ledger());
            let Passed {
                panes,
                in_step,
                complete,
                failed,
            } = self.pass(&mut fold, &mut requests, agents.as_deref(), &mut rebased);
            followed.close_all_but(|herd| fold.place().follows(herd));
            let synced = |herd: &str| fold.states().get(herd).map_or(0, |s| s.cursor);
            let herds = self.log.herds().unwrap_or_default().into_iter();
            let herds = herds.filter(|herd| fold.place().follows(herd));
            let herds = herds.map(|herd| Published {
                cursor: synced(&herd),
                herd,
            });
            followed.open(herds, &self.hosting, self.poll);
            for failure in failed.iter().filter(|f| !said.contains(f)) {
                eprintln!("loopherd: {failure}");
            }
            said = failed;
            let (mut synced, missed): (BTreeMap<_, _>, BTreeMap<_, _>) =
                (panes.into_iter()).partition(|(herd, _)| in_step.contains(herd));
            // One whose members here all left the ledger has no panes.
            for herd in in_step {
                synced.entry(herd).or_default();
            }
            pushed.failed(missed);
            let panes = pushed.passed(synced, complete);
            self.watch.show_open(panes, pushed.open());
            match self.watch.signals.recv_timeout(self.poll) {
                Ok(Signal::Invalidated) => pushed.changed(),
                Ok(Signal::Live(_)) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => std::thread::sleep(self.poll),
            }
        }
    }

    /// Syncs the fold, runs the requests addressed here, queues what
    /// changed, and sends. The first fold synced of a herd not in `rebased` is
    /// what's taken as last queued: at a start, and once a deleted herd is
    /// shared again (D557).
    fn pass(
        &self,
        fold: &mut JoinedAuthority,
        requests: &mut Requests,
        agents: Option<&[Agent]>,
        rebased: &mut BTreeSet<String>,
    ) -> Passed {
        let mut failed = vec![];
        fold.configure(self.dirs.config);
        requests.follow(fold.place().clone());
        let synced = fold.sync();
        match &synced {
            Ok(warning) => failed.extend(warning.clone()),
            Err(e) => failed.push(format!("sync the authority's herds: {e:#}")),
        }
        let ran = crate::joined::hosting(self.dirs, &self.key, self.url, Members::Every).and_then(
            |hosting| {
                let paths = crate::herd::Paths {
                    home: self.dirs.home.to_path_buf(),
                    ..crate::herd::Paths::of(&hosting)?
                };
                Ok(requests.pass(&*self.log, &self.desk.on(hosting, &paths)))
            },
        );
        match ran {
            Ok(ran) => failed.extend(ran),
            Err(e) => failed.push(format!("run the requests addressed here: {e:#}")),
        }
        let place = fold.place().clone();
        let outbox = Outbox::following(place.clone(), self.dirs.state);
        let mut panes = BTreeMap::<String, Vec<String>>::new();
        let queued = crate::joined::hosting(self.dirs, &self.key, self.url, Members::Own).and_then(
            |hosting| {
                let entries = hosting.ledger().entries()?;
                for record in entries.into_values().filter(|r| !r.retired) {
                    if let Some(herd) = record.herd.filter(|herd| place.follows(herd)) {
                        panes.entry(herd).or_default().push(record.pane_id);
                    }
                }
                if synced.is_ok() {
                    rebased.retain(|herd| fold.states().contains_key(herd));
                }
                let due =
                    |herd: &String| !rebased.contains(herd) || outbox.refused_without_log(herd);
                let due: Vec<_> = match synced.is_ok() {
                    true => fold.states().iter().filter(|(herd, _)| due(herd)).collect(),
                    false => vec![],
                };
                if !due.is_empty() {
                    let label = hosting
                        .ledger()
                        .host()
                        .context("this machine has no host label")?;
                    let herds: Vec<String> = due.iter().map(|(herd, _)| herd.to_string()).collect();
                    outbox.rebase(due, label)?;
                    rebased.extend(herds);
                }
                outbox.queue(&hosting, self.dirs.home, agents)
            },
        );
        let queued = queued.unwrap_or_else(|e| QueuePass {
            failed: vec![e],
            ..QueuePass::default()
        });
        let said = |e| format!("queue this machine's members' writes: {e:#}");
        let complete = queued.failed.is_empty();
        failed.extend(queued.failed.iter().map(said));
        failed.extend(outbox.send(&*self.log, SystemTime::now()));
        Passed {
            panes,
            in_step: queued.in_step,
            complete,
            failed,
        }
    }
}

/// What one [`MembersHost::pass`] did.
struct Passed {
    /// The panes of this machine's unretired members, by herd; none when its ledger couldn't be read.
    panes: BTreeMap<String, Vec<String>>,
    /// The herds whose changes were queued, herdr's answer included.
    in_step: BTreeSet<String>,
    /// Whether that is every herd with members here.
    complete: bool,
    failed: Vec<String>,
}

/// The herds a host loop follows as their host or their members', one
/// thread each; the threads stop once [`Following::stopping`]'s guard drops.
#[derive(Default)]
struct Following {
    /// Each herd's own stop.
    herds: std::cell::RefCell<BTreeMap<String, FollowStop>>,
}

impl Following {
    /// Follows each of `herds` not followed yet, from its cursor, reopening
    /// a follow that fails after `poll`.
    fn open(
        &self,
        herds: impl IntoIterator<Item = Published>,
        hosting: &Arc<Follows>,
        poll: Duration,
    ) {
        for Published { herd, cursor } in herds {
            let stop = FollowStop::default();
            match self.herds.borrow_mut().entry(herd.clone()) {
                Entry::Occupied(_) => continue,
                Entry::Vacant(free) => free.insert(stop.clone()),
            };
            let hosting = hosting.clone();
            // Detached: one that is connecting mustn't hold up a stop.
            std::thread::spawn(move || {
                let mut follow = hosting(&herd, cursor);
                follow.stopped_by(&stop);
                while !stop.is_stopped() {
                    if follow.next().is_err() {
                        std::thread::sleep(poll);
                    }
                }
            });
        }
    }

    /// Stops following each herd not `kept`, so the authority refuses requests to it.
    fn close_all_but(&self, kept: impl Fn(&str) -> bool) {
        self.herds.borrow_mut().retain(|herd, stop| {
            let kept = kept(herd);
            if !kept {
                stop.stop();
            }
            kept
        });
    }

    fn stopping(&self) -> impl Drop + '_ {
        struct Stop<'a>(&'a Following);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.close_all_but(|_| false);
            }
        }
        Stop(self)
    }
}

/// `$STATE/authority/host.lock`, which `loopherd host` holds for its life.
pub fn host_lock_path(state: &Path) -> PathBuf {
    state.join("authority").join("host.lock")
}

/// Takes the one lock each `loopherd host` on the state in `state` holds,
/// whichever herds it is for; refuses while another holds it.
pub fn take_host_lock(state: &Path) -> Result<Lock> {
    let path = host_lock_path(state);
    std::fs::create_dir_all(path.parent().unwrap_or(state))
        .with_context(|| format!("create {}", state.display()))?;
    let file = lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    match Lock::try_take(file).with_context(|| format!("lock {}", path.display()))? {
        Some(held) => Ok(held),
        None => {
            let holder =
                lock::live_holder(&path).map_or_else(String::new, |pid| format!(" (pid {pid})"));
            bail!("another loopherd host{holder} holds {}", path.display())
        }
    }
}

/// Whether a `loopherd host` runs for the state in `state`, probed with the
/// same non-blocking take it uses.
pub fn host_running(state: &Path) -> Result<bool> {
    let path = host_lock_path(state);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let free = Lock::try_take(file).with_context(|| format!("lock {}", path.display()))?;
    Ok(free.is_none())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herd::Paths;
    use crate::herd_log::InProcessLog;
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr, FakeSubscriber};
    use crate::ledger::{AgentRecord, Process};
    use crate::process::Procs;
    use crate::subagent_view::screens::MAIN_VIEW;
    use crate::test_fakes::{Half, Panicking};
    use requests::People;

    const PANE: &str = "w9:p9";
    const NO_PRS: crate::github::fake::FakePrs =
        crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));

    fn me() -> Process {
        let pid = std::process::id();
        let start = crate::process::ProcFs.start(pid).unwrap();
        Process { pid, start }
    }

    fn answer(log: &InProcessLog, herd: &str) -> Option<(String, Value)> {
        let events = log.read_after(herd, 0).ok()?;
        let done = events
            .into_iter()
            .find(|e| e.body["kind"] == "request.done")?;
        Some((done.write_id, done.body))
    }

    #[test]
    fn the_loop_answers_a_tell_in_the_in_process_log_and_publishes_the_herd() {
        let dir = tempfile::tempdir().unwrap();
        let mut authority = EmbeddedAuthority::at(dir.path());
        authority
            .herds()
            .create("alpha", "repo = \"/src/app\"\n", &[], &|| Ok(()))
            .unwrap();
        let record = serde_json::from_value(json!({
            "name": "lh-1", "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "herd": "alpha",
        }))
        .unwrap();
        authority.ledger_mut().record(record).unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]).with_agent("lh-1");
        herdr.set_screen(PANE, MAIN_VIEW);
        let paths = Paths::under(dir.path());
        let log = InProcessLog::new(crate::herd_state::fold);
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"});
        log.append("alpha", "laptop-1", tell).unwrap();
        let host = HostLoop {
            log: &log,
            hosting: None,
            label: Writer::Authority,
            desk: Desk {
                authority,
                paths: &paths,
                herdr: &herdr,
                procs: &crate::process::ProcFs,
                process: me(),
                claude_dir: None,
                live: |session| session.to_string(),
                backgrounded: |_, _| None,
                spawn_waiter: |_, _| Ok(()),
                prs: &NO_PRS,
                lfs: &crate::lfs_lock::GitLfs,
                people: People::Local,
                notify: |_, _, _| {},
            },
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            places: None,
            request_poll: Duration::from_millis(10),
            sharing: None,
        };

        let stop = Arc::new(AtomicBool::new(false));
        let answered = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(20);
                let answered = loop {
                    let published = log.snapshot("alpha").ok();
                    let published =
                        published.is_some_and(|s| s.state["ledger"]["lh-1"].is_object());
                    match answer(&log, "alpha") {
                        Some(done) if published => break Some(done),
                        _ if Instant::now() > deadline => break None,
                        _ => std::thread::sleep(Duration::from_millis(10)),
                    }
                };
                stop.store(true, Ordering::SeqCst);
                answered
            });
            host.run(stop.clone());
            waiting.join().unwrap()
        });

        let (write_id, body) = answered.expect("the tell is answered and the herd published");
        assert_eq!(write_id, "authority:done-1");
        assert_eq!(body["code"], 0);
        assert_eq!(body["message"], "told lh-1; it's working");
        assert_eq!(
            herdr.prompts(),
            [("lh-1".to_string(), "rebase".to_string())]
        );
    }

    #[test]
    fn a_running_host_publishes_that_its_herd_is_out_of_work() {
        let dir = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(dir.path());
        let definition = format!(
            "repo = {:?}\nworkspace = \"app\"\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"echo\"\nmax = 1\n",
            dir.path()
        );
        let herds = authority.herds();
        herds.create("alpha", &definition, &[], &|| Ok(())).unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]);
        let paths = Paths::under(dir.path());
        let log = InProcessLog::new(crate::herd_state::fold);
        let host = HostLoop {
            log: &log,
            hosting: None,
            label: Writer::Authority,
            desk: crate::test_fakes::desk(authority, &paths, &herdr, People::Local),
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            places: None,
            request_poll: Duration::from_millis(10),
            sharing: None,
        };

        let stop = Arc::new(AtomicBool::new(false));
        let out = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(60);
                let out = loop {
                    let state = log.snapshot("alpha").map(|s| s.state).unwrap_or_default();
                    let out = state["loop"]["out_of_work"].clone();
                    if !out.is_null() || Instant::now() > deadline {
                        break out;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                stop.store(true, Ordering::SeqCst);
                out
            });
            host.run(stop.clone());
            waiting.join().unwrap()
        });

        assert_eq!(out["refused"], 0, "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn a_stopped_host_kills_the_check_command_it_was_running() {
        let dir = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(dir.path());
        let pid = dir.path().join("pid");
        let definition = format!(
            "repo = {:?}\nworkspace = \"app\"\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"echo $$ > pid.new; mv pid.new pid; sleep 50; true\"\nmax = 1\n",
            dir.path()
        );
        let herds = authority.herds();
        herds.create("alpha", &definition, &[], &|| Ok(())).unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]);
        let paths = Paths::under(dir.path());
        let log = InProcessLog::new(crate::herd_state::fold);
        let host = HostLoop {
            log: &log,
            hosting: None,
            label: Writer::Authority,
            desk: crate::test_fakes::desk(authority, &paths, &herdr, People::Local),
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            places: None,
            request_poll: Duration::from_millis(10),
            sharing: None,
        };

        let stop = Arc::new(AtomicBool::new(false));
        let stopped = std::thread::scope(|scope| {
            let stopping = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !pid.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                stop.store(true, Ordering::SeqCst);
                Instant::now()
            });
            host.run(stop.clone());
            stopping.join().unwrap()
        });

        assert!(stopped.elapsed() < Duration::from_secs(10));
        let pid: i32 = std::fs::read_to_string(&pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "{pid} still runs");
    }

    /// Whether a loop whose `half` panics passes the panic on; an error if it's still running after 10 s.
    fn panics_on(half: Half) -> Result<bool, RecvTimeoutError> {
        let dir = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]);
        let paths = Paths::under(dir.path());
        let authority = EmbeddedAuthority::at(dir.path());
        let host = HostLoop {
            log: &Panicking(half),
            hosting: None,
            label: Writer::Authority,
            desk: crate::test_fakes::desk(authority, &paths, &herdr, People::Local),
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            places: None,
            request_poll: Duration::from_millis(10),
            sharing: None,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (ended, received) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let stopping = stop.clone();
            scope.spawn(move || {
                let ran = catch_unwind(AssertUnwindSafe(|| host.run(stopping)));
                ended.send(ran.is_err()).unwrap();
            });
            let in_time = received.recv_timeout(Duration::from_secs(10));
            stop.store(true, Ordering::SeqCst);
            in_time
        })
    }

    #[test]
    fn a_runner_that_dies_ends_the_whole_loop() {
        assert_eq!(panics_on(Half::Runner), Ok(true));
    }

    #[test]
    fn a_publisher_that_dies_ends_the_whole_loop() {
        assert_eq!(panics_on(Half::Publisher), Ok(true));
    }

    /// The `request` bodies `log` holds for `herd`, as `(write_id, verb)`.
    fn requests(log: &InProcessLog, herd: &str) -> Vec<(String, String)> {
        let events = log.read_after(herd, 0).unwrap();
        let requests = events.into_iter().filter(|e| e.body["kind"] == "request");
        requests
            .map(|e| (e.write_id, e.body["verb"].as_str().unwrap().to_string()))
            .collect()
    }

    /// Folds each host verb in `herd`'s log into the event its desktop
    /// publishes once it has applied it.
    fn publish_as_the_desktop(log: &InProcessLog, herd: &str) {
        for event in log.read_after(herd, 0).unwrap() {
            let body = &event.body;
            let (member, id) = (&body["member"], format!("authority:sync-{}", event.seq));
            let published = match body["verb"].as_str() {
                Some("member_set") => {
                    json!({"kind": "ledger.member_set", "member": member, "record": body["record"]})
                }
                Some("pane_state") => {
                    json!({"kind": "pane.state", "member": member, "state": body["state"]})
                }
                _ => continue,
            };
            log.append(herd, &id, published).unwrap();
        }
    }

    #[test]
    fn a_starting_host_queues_what_the_authority_lacks_of_its_members_and_nothing_it_holds() {
        let root = tempfile::tempdir().unwrap();
        let (state, config) = (root.path().join("state"), root.path().join("config"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let mut stores = EmbeddedAuthority::new(&state, Some(&config));
        let record = serde_json::from_value(json!({
            "name": "pr-7", "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": "laptop",
        }))
        .unwrap();
        stores.ledger_mut().record(record).unwrap();
        let entry = crate::report::Entry::new(
            std::time::SystemTime::now(),
            crate::report::Body::report(crate::report::Kind::Done, "merged"),
        );
        stores.mailboxes().append("pr-7", &entry).unwrap();
        let outbox = Outbox::in_state(&state);
        outbox.queue(&stores, root.path(), None).unwrap();
        // Lost after the queue saw the writes, as a crash between the two would.
        std::fs::remove_file(state.join("authority/outbox/alpha.jsonl")).unwrap();
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        log.append("alpha", "authority:sync-1", defined).unwrap();
        let observed = crate::herd_state::observe(&stores, "alpha", root.path()).unwrap();
        let set = json!({"kind": "ledger.member_set", "member": "pr-7", "record": observed["ledger"]["pr-7"]});
        log.append("alpha", "authority:sync-2", set).unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]).with_agent("pr-7");
        let paths = Paths::under(root.path());
        let host = || MembersHost {
            log: log.clone(),
            hosting: crate::test_fakes::quiet_follows(),
            key: [3; 32],
            url: "https://desk:7443",
            dirs: Dirs {
                state: &state,
                config: &config,
                home: root.path(),
            },
            desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
            places: None,
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            poll: Duration::from_millis(10),
        };

        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let running = scope.spawn(|| host().run(&stop));
            let deadline = Instant::now() + Duration::from_secs(20);
            let appended = || {
                requests(&log, "alpha")
                    .iter()
                    .any(|(_, v)| v == "mailbox_append")
            };
            while !appended() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            // A few more passes, so a member_set queued late would be sent too.
            std::thread::sleep(Duration::from_millis(100));
            stop.store(true, Ordering::SeqCst);
            running.join().unwrap();
        });

        let verbs: Vec<String> = requests(&log, "alpha")
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        assert!(verbs.contains(&"mailbox_append".to_string()), "{verbs:?}");
        assert!(!verbs.contains(&"member_set".to_string()), "{verbs:?}");
    }

    /// Runs `check` on a joined host with one member, pr-7 of `alpha`, which
    /// its desktop shares on a log whose herds can be deleted. `check` gets
    /// that log, the host's stores and outbox, and what runs one pass.
    fn with_a_deletable_herd(
        check: impl FnOnce(
            &crate::test_fakes::DeletingLog,
            &mut EmbeddedAuthority,
            &Outbox,
            &mut dyn FnMut(),
        ),
    ) {
        let root = tempfile::tempdir().unwrap();
        let (state, config) = (root.path().join("state"), root.path().join("config"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let log = Arc::new(crate::test_fakes::DeletingLog::new());
        let mut stores = EmbeddedAuthority::new(&state, Some(&config));
        stores.ledger_mut().record(pr_7()).unwrap();
        share_from_the_desktop(&*log);
        let herdr = FakeHerdr::new(&[("w9", "desk")]).with_agent("pr-7");
        let paths = Paths::under(root.path());
        let host = MembersHost {
            log: log.clone(),
            hosting: crate::test_fakes::quiet_follows(),
            key: [3; 32],
            url: "https://desk:7443",
            dirs: Dirs {
                state: &state,
                config: &config,
                home: root.path(),
            },
            desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
            places: None,
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            poll: Duration::from_millis(10),
        };
        let mut fold = JoinedAuthority::new(log.clone(), &state, &host.key);
        let mut requests = Requests::addressed(Writer::Device("laptop".into()), None);
        let mut rebased = Default::default();
        let mut pass = || drop(host.pass(&mut fold, &mut requests, None, &mut rebased));
        check(&log, &mut stores, &Outbox::in_state(&state), &mut pass);
    }

    fn pr_7() -> AgentRecord {
        serde_json::from_value(json!({
            "name": "pr-7", "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": "laptop",
        }))
        .unwrap()
    }

    /// Publishes `alpha` to `log` as its desktop has it, pr-7 unretired.
    fn share_from_the_desktop(log: &dyn HerdLog) {
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        log.append("alpha", "authority:adopt-1", defined).unwrap();
        let set = json!({"kind": "ledger.member_set", "member": "pr-7", "record": pr_7()});
        log.append("alpha", "authority:adopt-2", set).unwrap();
    }

    fn retire_pr_7(stores: &mut EmbeddedAuthority) {
        let retired = AgentRecord {
            retired: true,
            ..pr_7()
        };
        stores.ledger_mut().record(retired).unwrap();
    }

    fn retired_there(log: &dyn HerdLog) -> bool {
        log.snapshot("alpha").unwrap().state["ledger"]["pr-7"]["retired"] == true
    }

    #[test]
    fn a_retire_queued_as_its_herd_was_deleted_reaches_the_herd_once_it_is_shared_again() {
        with_a_deletable_herd(|log, stores, outbox, pass| {
            pass();
            retire_pr_7(stores);
            log.delete_all();
            pass();
            pass();
            let refused = outbox.refused();
            assert_eq!(refused.len(), 1, "{refused:?}");
            assert!(
                refused[0].contains("(member_set) with unknown_herd"),
                "{refused:?}"
            );
            assert_eq!(log.herds().unwrap(), Vec::<String>::new());

            share_from_the_desktop(log);
            pass();
            publish_as_the_desktop(&log.log(), "alpha");
            assert!(retired_there(log));
            assert_eq!(outbox.refused(), Vec::<String>::new());

            let entry = crate::report::Entry::new(
                std::time::SystemTime::now(),
                crate::report::Body::report(crate::report::Kind::Done, "merged"),
            );
            stores.mailboxes().append("pr-7", &entry).unwrap();
            pass();
            pass();

            let sent = requests(&log.log(), "alpha");
            let verbs: Vec<&str> = sent.iter().map(|(_, verb)| verb.as_str()).collect();
            assert_eq!(verbs, ["member_set", "mailbox_append"]);
            assert!(sent.iter().all(|(id, _)| !refused[0].contains(id.as_str())));
        });
    }

    #[test]
    fn a_retire_the_deleted_herd_took_but_never_answered_reaches_it_once_it_is_shared_again() {
        with_a_deletable_herd(|log, stores, outbox, pass| {
            pass();
            retire_pr_7(stores);
            pass();
            assert_eq!(requests(&log.log(), "alpha").len(), 1);
            log.delete_all();
            pass();
            share_from_the_desktop(log);
            pass();
            publish_as_the_desktop(&log.log(), "alpha");

            assert!(retired_there(log));
            assert_eq!(outbox.refused(), Vec::<String>::new());
        });
    }

    #[test]
    fn a_joined_hosts_loop_sends_its_members_writes_once() {
        let root = tempfile::tempdir().unwrap();
        let (state, config) = (root.path().join("state"), root.path().join("config"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        log.append("alpha", "authority:sync-1", defined).unwrap();
        let mut stores = EmbeddedAuthority::new(&state, Some(&config));
        let record = serde_json::from_value(json!({
            "name": "pr-7", "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": "laptop",
        }))
        .unwrap();
        stores.ledger_mut().record(record).unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]).with_agent("pr-7");
        let paths = Paths::under(root.path());
        let host = || MembersHost {
            log: log.clone(),
            hosting: crate::test_fakes::quiet_follows(),
            key: [3; 32],
            url: "https://desk:7443",
            dirs: Dirs {
                state: &state,
                config: &config,
                home: root.path(),
            },
            desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
            places: None,
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            poll: Duration::from_millis(10),
        };
        let run_until_sent = |verbs: usize| {
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let running = scope.spawn(|| host().run(&stop));
                let deadline = Instant::now() + Duration::from_secs(20);
                let sent = || requests(&log, "alpha").len() >= verbs;
                while !sent() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                stop.store(true, Ordering::SeqCst);
                running.join().unwrap();
            })
        };

        run_until_sent(2);
        let first = requests(&log, "alpha");
        publish_as_the_desktop(&log, "alpha");
        // A restart sends what was queued since, after what it sent before.
        let entry = crate::report::Entry::new(
            std::time::SystemTime::now(),
            crate::report::Body::report(crate::report::Kind::Done, "merged"),
        );
        stores.mailboxes().append("pr-7", &entry).unwrap();
        run_until_sent(3);

        let verbs: Vec<&str> = first.iter().map(|(_, verb)| verb.as_str()).collect();
        assert_eq!(verbs, ["member_set", "pane_state"]);
        let again = requests(&log, "alpha");
        assert_eq!(again[..2], first);
        assert_eq!(again[2].1, "mailbox_append");
        assert_eq!(again.len(), 3);
    }

    #[test]
    fn one_host_holds_a_state_dirs_lock_and_a_second_is_refused_until_it_ends() {
        let state = tempfile::tempdir().unwrap();
        assert!(!host_running(state.path()).unwrap());
        let held = take_host_lock(state.path()).unwrap();
        assert!(host_running(state.path()).unwrap());
        let refused = format!("{:#}", take_host_lock(state.path()).unwrap_err());
        assert!(refused.starts_with("another loopherd host"), "{refused}");
        drop(held);
        assert!(!host_running(state.path()).unwrap());
        take_host_lock(state.path()).unwrap();
    }

    /// Whether a joined machine sends its member's `blocked` when herdr
    /// pushes it after `breaks`, with `mends` run once herdr was asked for it.
    fn a_joined_host_sends_a_push(
        breaks: impl FnOnce(&FakeHerdr, &Path) + Send,
        mends: impl FnOnce(&Path) + Send,
    ) -> bool {
        use crate::herdr::AgentStatus;
        use crate::herdr::fake::Which;
        use std::sync::atomic::AtomicUsize;

        let root = tempfile::tempdir().unwrap();
        let (state, config) = (root.path().join("state"), root.path().join("config"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        log.append("alpha", "authority:sync-1", defined).unwrap();
        let mut stores = EmbeddedAuthority::new(&state, Some(&config));
        let record = serde_json::from_value(json!({
            "name": "pr-7", "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": "laptop",
        }))
        .unwrap();
        stores.ledger_mut().record(record).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let mut herdr = FakeHerdr::new(&[("w9", "desk")]).with_live_agent(Some("pr-7"), None, PANE);
        let counted = asked.clone();
        herdr.on_agents = Some(Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        herdr.set_status("pr-7", AgentStatus::Working);
        let subscriber = FakeSubscriber::default();
        let paths = Paths::under(root.path());
        let host = MembersHost {
            log: log.clone(),
            hosting: crate::test_fakes::quiet_follows(),
            key: [3; 32],
            url: "https://desk:7443",
            dirs: Dirs {
                state: &state,
                config: &config,
                home: root.path(),
            },
            desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
            places: None,
            watch: crate::tui::watcher::watch(subscriber.clone()),
            poll: Duration::from_millis(10),
        };
        let within = |limit: Duration, what: &dyn Fn() -> bool| {
            let given_up = Instant::now() + limit;
            while !what() && Instant::now() < given_up {
                std::thread::sleep(Duration::from_millis(5));
            }
            what()
        };
        let sent = |pane: &str| {
            let events = log.read_after("alpha", 0).unwrap();
            events
                .iter()
                .any(|e| e.body["verb"] == "pane_state" && e.body["state"] == pane)
        };

        let stop = AtomicBool::new(false);
        let stopping = &stop;
        std::thread::scope(|scope| {
            let running = scope.spawn(move || host.run(stopping));
            let started = within(Duration::from_secs(10), &|| {
                sent("working") && subscriber.open().len() == 2
            });
            std::thread::sleep(Duration::from_millis(100));
            breaks(&herdr, &state);
            herdr.set_status("pr-7", AgentStatus::Blocked);
            let before = asked.load(Ordering::SeqCst);
            subscriber.push(Which::Lifecycle);
            let read = within(Duration::from_secs(10), &|| {
                asked.load(Ordering::SeqCst) > before
            });
            std::thread::sleep(Duration::from_millis(100));
            mends(&state);
            let blocked = within(Duration::from_secs(5), &|| sent("blocked"));
            stop.store(true, Ordering::SeqCst);
            running.join().unwrap();
            assert!(started && read, "started: {started}, read: {read}");
            blocked
        })
    }

    #[test]
    fn a_joined_host_asks_again_after_a_push_whose_herdr_read_failed() {
        assert!(a_joined_host_sends_a_push(
            |herdr, _| herdr.fail_next_agents(1),
            |_| {}
        ));
    }

    #[test]
    fn a_joined_host_keeps_a_push_its_outbox_couldnt_take() {
        let ids = |state: &Path| state.join("authority/outbox/ids.json");
        let kept = std::sync::Mutex::new(vec![]);
        assert!(a_joined_host_sends_a_push(
            |_, state| {
                *kept.lock().unwrap() = std::fs::read(ids(state)).unwrap();
                std::fs::write(ids(state), "not json").unwrap();
            },
            |state| std::fs::write(ids(state), &*kept.lock().unwrap()).unwrap(),
        ));
    }

    #[test]
    fn a_joined_host_keeps_a_herd_current_while_a_later_one_is_unreadable() {
        a_joined_host_keeps_alpha_current_beside_an_unreadable("beta");
    }

    #[test]
    fn a_joined_host_keeps_a_herd_current_while_an_earlier_one_is_unreadable() {
        a_joined_host_keeps_alpha_current_beside_an_unreadable("aardvark");
    }

    /// Runs a joined machine with a member of `alpha` and one, bobby, of
    /// `unreadable`, whose mailbox can't be read until the end.
    fn a_joined_host_keeps_alpha_current_beside_an_unreadable(unreadable: &str) {
        use crate::herdr::AgentStatus;
        use crate::herdr::events::Subscription;
        use crate::herdr::fake::Which;
        use std::sync::atomic::AtomicUsize;

        let root = tempfile::tempdir().unwrap();
        let (state, config) = (root.path().join("state"), root.path().join("config"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        for herd in ["alpha", unreadable] {
            let defined =
                json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
            log.append(herd, "authority:sync-1", defined).unwrap();
        }
        let record = |name: &str, pane: &str, herd: &str| {
            serde_json::from_value(json!({
                "name": name, "pane_id": pane, "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
                "created": "2026-12-19T00:00:00Z", "herd": herd, "host": "laptop",
            }))
            .unwrap()
        };
        let mut stores = EmbeddedAuthority::new(&state, Some(&config));
        for (name, pane, herd) in [("pr-7", PANE, "alpha"), ("bobby", "w9:p5", unreadable)] {
            stores
                .ledger_mut()
                .record(record(name, pane, herd))
                .unwrap();
        }
        let mailbox = state.join("reports/bobby/mailbox.jsonl");
        std::fs::create_dir_all(&mailbox).unwrap();
        let mut herdr = FakeHerdr::new(&[("w9", "desk")])
            .with_live_agent(Some("pr-7"), None, PANE)
            .with_live_agent(Some("pr-8"), None, "w9:p8")
            .with_live_agent(Some("bobby"), None, "w9:p5");
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        herdr.on_agents = Some(Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        for name in ["pr-7", "pr-8", "bobby"] {
            herdr.set_status(name, AgentStatus::Working);
        }
        let subscriber = FakeSubscriber::default();
        let paths = Paths::under(root.path());
        let host = MembersHost {
            log: log.clone(),
            hosting: crate::test_fakes::quiet_follows(),
            key: [3; 32],
            url: "https://desk:7443",
            dirs: Dirs {
                state: &state,
                config: &config,
                home: root.path(),
            },
            desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
            places: None,
            watch: crate::tui::watcher::watch(subscriber.clone()),
            poll: Duration::from_millis(10),
        };
        let until = |what: &str, holds: &dyn Fn() -> bool| {
            let given_up = Instant::now() + Duration::from_secs(10);
            while !holds() {
                assert!(Instant::now() < given_up, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let sent = |herd: &str, member: &str, pane: &str| {
            let events = log.read_after(herd, 0).unwrap();
            events.iter().any(|e| {
                e.body["verb"] == "pane_state"
                    && e.body["member"] == member
                    && e.body["state"] == pane
            })
        };
        let watched = |panes: &[&str]| {
            let status = |pane: &&str| Subscription::AgentStatusChanged(pane.to_string());
            let panes: Vec<Subscription> = panes.iter().map(status).collect();
            subscriber.open().contains(&panes)
        };

        let stop = AtomicBool::new(false);
        let stopping = &stop;
        std::thread::scope(|scope| {
            let running = scope.spawn(move || host.run(stopping));
            let checking = scope.spawn(|| {
                until("pr-7 watched", &|| watched(&["w9:p5", PANE]));
                until("working sent", &|| sent("alpha", "pr-7", "working"));
                herdr.set_status("pr-7", AgentStatus::Blocked);
                subscriber.push(Which::Status);
                until("blocked sent", &|| sent("alpha", "pr-7", "blocked"));

                stores
                    .clone()
                    .ledger_mut()
                    .record(record("pr-8", "w9:p8", "alpha"))
                    .unwrap();
                until("pr-8 watched", &|| watched(&["w9:p5", "w9:p8", PANE]));
                until("pr-8 sent", &|| sent("alpha", "pr-8", "working"));

                std::thread::sleep(Duration::from_millis(100));
                let before = asked.load(Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                assert_eq!(asked.load(Ordering::SeqCst), before, "read with no push");

                assert!(!sent(unreadable, "bobby", "working"));
                std::fs::remove_dir(&mailbox).unwrap();
                until("bobby sent", &|| sent(unreadable, "bobby", "working"));
            });
            let checked = checking.join();
            stop.store(true, Ordering::SeqCst);
            running.join().unwrap();
            checked.unwrap_or_else(|panic| resume_unwind(panic));
        });
    }

    /// An answered request's herd, code and message.
    type Answered = (String, i64, String);

    /// What a laptop's private herd and its live member are called.
    #[derive(Clone, Copy)]
    struct Private<'a> {
        herd: &'a str,
        member: &'a str,
        /// Whether that member and pr-9 share a worktree, a folder of the member's name.
        shares_worktree: bool,
    }

    const TOPSECRET: Private = Private {
        herd: "topsecret",
        member: "my-1",
        shares_worktree: false,
    };

    /// [`answers_beside`] the private herd `topsecret` and its member my-1.
    fn answers_of_a_host_with_a_private_herd(
        theirs: &[&str],
        asked: &[(&str, Value)],
    ) -> (Vec<Answered>, BTreeMap<String, AgentRecord>) {
        answers_beside(TOPSECRET, theirs, asked)
    }

    /// [`answers_of`] a laptop as it comes.
    fn answers_beside(
        private: Private,
        theirs: &[&str],
        asked: &[(&str, Value)],
    ) -> (Vec<Answered>, BTreeMap<String, AgentRecord>) {
        answers_of(private, |_| {}, theirs, asked)
    }

    /// A laptop before it runs anything, for a test to change.
    struct Laptop<'a> {
        root: &'a Path,
        repo: &'a Path,
        /// The herd file of alpha and of the private herd.
        definition: &'a mut String,
        herdr: &'a mut FakeHerdr,
        /// pr-9's pane, when not the private member's.
        own_pane: &'a mut Option<String>,
    }

    /// One pass of `loopherd host` on a laptop that follows alpha, with live
    /// member pr-9, and has the herd of `private`, with its live member in
    /// pr-9's pane and a retired pr-7, while each of `asked`, a herd and a
    /// request, waits in the authority's log. Returns the answers, code and
    /// message, by herd, with the laptop's folder as `<root>`, and its ledger
    /// after. The desktop runs `theirs`, members of alpha, and `arrange`
    /// changes the laptop first.
    fn answers_of(
        private: Private,
        arrange: impl FnOnce(Laptop),
        theirs: &[&str],
        asked: &[(&str, Value)],
    ) -> (Vec<Answered>, BTreeMap<String, AgentRecord>) {
        let root = tempfile::tempdir().unwrap();
        let (state, config) = (root.path().join("state"), root.path().join("config"));
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(config.join("herds")).unwrap();
        std::fs::write(config.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let mut definition = format!(
            "repo = {:?}\n[template.pr]\nparams = [\"n\"]\nprompt = \"review {{n}}\"\n",
            repo.to_str().unwrap()
        );
        let mut herdr = FakeHerdr::new(&[("w9", "desk")]);
        let mut own_pane = None;
        arrange(Laptop {
            own_pane: &mut own_pane,
            root: root.path(),
            repo: &repo,
            definition: &mut definition,
            herdr: &mut herdr,
        });
        let file = format!("herds/{}.toml", private.herd);
        std::fs::write(config.join(file), &definition).unwrap();
        let worktree = (private.shares_worktree)
            .then(|| root.path().join("repo-worktrees").join(private.member));
        if let Some(worktree) = &worktree {
            std::fs::create_dir_all(worktree).unwrap();
        }
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        for herd in ["alpha", private.herd] {
            let defined = json!({"kind": "herd.defined", "definition": definition, "prompts": {}});
            log.append(herd, "authority:sync-1", defined).unwrap();
        }
        for name in theirs {
            let record = json!({
                "name": name, "pane_id": "w1:p1", "session_id": null, "repo": repo,
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
                "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": "desk",
            });
            let set = json!({"kind": "ledger.member_set", "member": name, "record": record});
            log.append("alpha", &format!("desk:set-{name}"), set)
                .unwrap();
        }
        for (n, (herd, request)) in asked.iter().enumerate() {
            let mut request = request.clone();
            request["kind"] = json!("request");
            request["host"] = json!("laptop");
            request["actor"] = json!({"person": "p-olive", "device": "desk", "role": "owner"});
            log.append(herd, &format!("desk:{n}"), request).unwrap();
        }
        let pane = herdr.add_tab("w9", private.member, &repo, false);
        let herdr = herdr.with_live_agent(Some(private.member), None, &pane);
        let mut stores = EmbeddedAuthority::new(&state, Some(&config));
        for (name, herd, retired) in [
            ("pr-9", "alpha", false),
            (private.member, private.herd, false),
            ("pr-7", private.herd, true),
        ] {
            let pane = match &own_pane {
                Some(own) if name == "pr-9" => own,
                _ => &pane,
            };
            let record = serde_json::from_value(json!({
                "name": name, "pane_id": pane, "session_id": null, "repo": repo,
                "worktree": worktree, "workspace": "w9", "prompt": null, "prompt_sent": true,
                "created": "2026-12-19T00:00:00Z", "herd": herd, "host": "laptop",
                "retired": retired, "socket": FAKE_SOCKET,
            }));
            stores.ledger_mut().record(record.unwrap()).unwrap();
        }
        let paths = Paths::under(root.path());
        let host = MembersHost {
            log: log.clone(),
            hosting: crate::test_fakes::quiet_follows(),
            key: [3; 32],
            url: "https://desk:7443",
            dirs: Dirs {
                state: &state,
                config: &config,
                home: root.path(),
            },
            desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
            places: None,
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            poll: Duration::from_millis(10),
        };
        let mut fold = JoinedAuthority::new(host.log.clone(), &state, &host.key);
        let mut requests = Requests::addressed(Writer::Device("laptop".into()), None);

        let passed = host.pass(&mut fold, &mut requests, None, &mut BTreeSet::new());

        assert!(passed.failed.is_empty(), "{:?}", passed.failed);
        let mut answers = vec![];
        for herd in ["alpha", private.herd] {
            let events = log.read_after(herd, 0).unwrap().into_iter();
            for done in events.filter(|e| e.body["kind"] == "request.done") {
                let message = done.body["message"].as_str().unwrap();
                let message = message.replace(root.path().to_str().unwrap(), "<root>");
                let message = message.replace('\\', "/");
                answers.push((herd.into(), done.body["code"].as_i64().unwrap(), message));
            }
        }
        (answers, stores.ledger().entries().unwrap())
    }

    #[test]
    fn a_members_host_refuses_a_request_in_the_log_of_a_herd_it_doesnt_follow() {
        let retire = json!({"verb": "retire", "member": "my-1", "close": false, "force": true});

        let (answers, ledger) =
            answers_of_a_host_with_a_private_herd(&[], &[("topsecret", retire)]);

        let refusal = "refused: this machine doesn't follow herd topsecret";
        assert_eq!(answers, [("topsecret".into(), 2, refusal.into())]);
        assert!(!ledger["my-1"].retired);
    }

    #[test]
    fn no_answer_to_a_request_names_a_private_herd_or_member_it_didnt_ask_about() {
        let add = |n: &str, dry_run: bool| json!({"verb": "add", "template": "pr", "params": [n], "dry_run": dry_run, "ready_timeout": 1});
        let asked = [
            add("7", false),
            add("7", true),
            json!({"verb": "tell", "member": "pr-9", "text": "rebase"}),
            json!({"verb": "restart", "member": "pr-9", "force": true}),
            json!({"verb": "retire", "member": "pr-9", "close": true, "force": true}),
            json!({"verb": "release", "member": "pr-9", "keep_branch": false, "drop_branch": false}),
        ]
        .map(|request| ("alpha", request));

        let (answers, ledger) = answers_of_a_host_with_a_private_herd(&[], &asked);

        assert_eq!(answers.len(), asked.len(), "{answers:#?}");
        for (_, _, message) in &answers {
            for name in ["topsecret", "my-1", "pr-7"] {
                assert!(!message.contains(name), "{name}: {answers:#?}");
            }
        }
        let taken = "refused: this machine can't give a member of herd alpha that name; pick \
                     another name, or another host";
        for add in &answers[..2] {
            assert_eq!((add.1, add.2.as_str()), (2, taken), "{answers:#?}");
        }
        assert!(
            answers[4].2.contains("pane belongs to [private]"),
            "{answers:#?}"
        );
        assert!(ledger["pr-9"].retired && !ledger["my-1"].retired);
    }

    #[test]
    fn an_answer_keeps_a_private_members_name_that_a_followed_herds_member_elsewhere_has_too() {
        let retire = json!({"verb": "retire", "member": "pr-9", "close": true, "force": true});

        let (answers, _) = answers_of_a_host_with_a_private_herd(&["my-1"], &[("alpha", retire)]);

        assert!(
            answers[0].2.contains("pane belongs to my-1"),
            "{answers:#?}"
        );
    }

    /// Names that are also words of loopherd's own answers.
    const ORDINARY: [&str; 9] = [
        "machine", "host", "herd", "member", "name", "main", "loopherd", "pane", "retire",
    ];

    /// Requests of each verb a joined machine runs, in runs of a pass each:
    /// the refusals of a taken name first, and a retire of pr-9, whose pane
    /// the private member has, after what needs it live.
    fn one_of_each_verb() -> [Vec<(&'static str, Value)>; 3] {
        let add = |dry_run: bool| json!({"verb": "add", "template": "pr", "params": ["7"], "dry_run": dry_run, "ready_timeout": 1});
        let retire = |member: &str, close: bool| json!({"verb": "retire", "member": member, "close": close, "force": true});
        let first = vec![
            add(false),
            add(true),
            json!({"verb": "tell", "member": "pr-9", "text": "rebase"}),
            json!({"verb": "restart", "member": "pr-9", "force": true}),
            json!({"verb": "note", "member": "pr-9", "text": "done"}),
            retire("pr-9", true),
            json!({"verb": "release", "member": "pr-9", "keep_branch": false, "drop_branch": false}),
            retire("pr-8", true),
        ];
        let reap = vec![json!({"verb": "reap", "member": "pr-9", "outcome": "merged"})];
        [first, reap, vec![retire("pr-9", false)]]
            .map(|run| run.into_iter().map(|request| ("alpha", request)).collect())
    }

    #[test]
    fn an_answer_is_the_same_whatever_a_private_herd_or_member_is_called() {
        let runs = one_of_each_verb();
        let asked: std::collections::BTreeSet<&str> = (runs.iter().flatten())
            .map(|(_, request)| request["verb"].as_str().unwrap())
            .collect();
        assert_eq!(asked, requests::MEMBER_HOST_VERBS.into());
        let answers = |private: Private| -> Vec<Answered> {
            let answered = |run: &Vec<_>| answers_beside(private, &[], run).0;
            runs.iter().flat_map(answered).collect()
        };
        for shares_worktree in [false, true] {
            let topsecret = Private {
                shares_worktree,
                ..TOPSECRET
            };
            let expected = answers(topsecret);
            assert_eq!(expected.len(), runs.iter().flatten().count());
            let taken = "refused: this machine can't give a member of herd alpha that name; pick \
                         another name, or another host";
            assert_eq!([&*expected[0].2, &*expected[1].2], [taken; 2]);
            for (_, _, closed) in [&expected[5], &expected[8]] {
                assert!(closed.contains("pane belongs to [private]"), "{closed}");
                let kept = "kept <root>/repo-worktrees/[private]: in use by [private]";
                assert_eq!(closed.contains(kept), shares_worktree, "{closed}");
            }

            for word in ORDINARY {
                let herd = Private {
                    herd: word,
                    ..topsecret
                };
                let member = Private {
                    member: word,
                    ..topsecret
                };
                for (kind, private) in [("herd", herd), ("member", member)] {
                    assert_eq!(answers(private), expected, "a private {kind} called {word}");
                }
            }
        }
    }

    #[test]
    fn an_answer_keeps_a_private_name_its_sender_typed_but_not_one_only_its_keys_hold() {
        let retire =
            |name: &str| json!({"verb": "retire", "member": name, "close": true, "force": true});
        let called = |member| Private {
            member,
            ..TOPSECRET
        };

        let (typed, _) = answers_beside(called("my-1"), &[], &[("alpha", retire("my-1"))]);
        let refused = "refused: my-1 isn't a member of herd alpha";
        assert_eq!(typed, [("alpha".into(), 2, refused.into())]);

        for key in [
            "member", "retire", "force", "owner", "laptop", "desk", "p-olive", "request",
        ] {
            let (answers, _) = answers_beside(called(key), &[], &[("alpha", retire("pr-9"))]);
            let said = &answers[0].2;
            assert!(said.contains("pane belongs to [private]"), "{key}: {said}");
        }
    }
    #[test]
    fn an_answer_cuts_a_private_folder_of_the_worktree_an_add_would_use_unless_it_was_typed() {
        let prompted = Arc::new(Mutex::new(vec![]));
        let answers = |folder: &str| {
            let arrange = |laptop: Laptop| {
                use crate::worktree::testing::{git, repo_with_origin_main_file};
                repo_with_origin_main_file(laptop.repo, "a", "a");
                let worktree = laptop.root.join(folder).join("pr-12");
                let args = ["worktree", "add", "--quiet", "-b", "pr-12"];
                let args = [&args[..], &[worktree.to_str().unwrap()]].concat();
                git(laptop.repo, &args).unwrap();
                let prompt = "review {n} in {worktree}\"\nbranch = \"pr-{n}";
                let changed = laptop.definition.replace("review {n}", prompt);
                let changed = format!("workspace = \"desk\"\n{changed}");
                *laptop.definition = changed.replace("[\"n\"]", "[\"n\", \"why\"]");
                let prompted = prompted.clone();
                laptop.herdr.on_prompt = Some(Box::new(move |text| {
                    prompted.lock().unwrap().push(text.replace('\\', "/"));
                }));
            };
            let add = |why: &str, dry_run: bool| json!({"verb": "add", "template": "pr", "params": ["12", why], "dry_run": dry_run, "ready_timeout": 5});
            let asked = [add("a", true), add("topsecret", true), add("a", false)];
            let asked = asked.map(|request| ("alpha", request));
            answers_of(TOPSECRET, arrange, &[], &asked).0
        };

        let told = answers("topsecret");

        // The last one ran, so the herd's log has the new member's whole record,
        // its worktree included; a cut there would say which part is private.
        for (at, folder) in [(0, "[private]"), (1, "topsecret"), (2, "topsecret")] {
            let said = &told[at].2;
            let works_in = format!("/{folder}/pr-12");
            let worktree = said.lines().find(|line| line.starts_with("worktree "));
            assert!(worktree.unwrap().ends_with(&works_in), "{at}: {told:#?}");
            let prompt = said.lines().find(|line| line.starts_with("review 12 in "));
            assert_eq!(prompt.is_some(), at < 2, "{at}: {told:#?}");
            assert!(
                prompt.is_none_or(|line| line.ends_with(&works_in)),
                "{told:#?}"
            );
        }
        // The member itself is told where it works.
        let prompted = prompted.lock().unwrap();
        assert!(prompted[0].contains("/topsecret/pr-12"), "{prompted:?}");
    }

    #[test]
    fn an_answer_to_a_request_that_panicked_gives_no_reason() {
        let tell = json!({"verb": "tell", "member": "pr-9", "text": "rebase"});
        let arrange = |laptop: Laptop| {
            let pane = laptop.herdr.add_tab("w9", "pr-9", laptop.repo, false);
            let herdr = std::mem::replace(laptop.herdr, FakeHerdr::new(&[]));
            *laptop.herdr = herdr.with_live_agent(Some("pr-9"), None, &pane);
            laptop.herdr.on_prompt = Some(Box::new(|_| panic!("no topsecret here")));
            *laptop.own_pane = Some(pane);
        };

        let (answers, _) = answers_of(TOPSECRET, arrange, &[], &[("alpha", tell)]);

        let said = "loopherd panicked running this request, which may have half run: the \
                    machine's stderr says why";
        assert_eq!(answers, [("alpha".into(), 1, said.into())]);
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_this_machines_herdr_session() {
        let retire = json!({"verb": "retire", "member": "pr-9", "close": false, "force": false});
        let arrange = |laptop: Laptop| {
            let session = "/home/me/.config/herdr/sessions/topsecret/herdr.sock";
            laptop.herdr.socket = Some(session.into());
        };

        let (answers, _) = answers_of(TOPSECRET, arrange, &[], &[("alpha", retire)]);

        let said = &answers[0].2;
        let here = "not this one (/home/me/.config/herdr/sessions/[private]/herdr.sock)";
        assert!(said.contains(here), "{said}");
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_a_longer_folder_name() {
        let retire = json!({"verb": "retire", "member": "pr-9", "close": true, "force": true});
        for (folder, cut) in [
            ("topsecret.io", "[private].io"),
            ("topsecret-worktrees", "[private]-worktrees"),
            ("my-1.d", "[private].d"),
        ] {
            let cwd = |laptop: Laptop| {
                let folder = laptop.root.join(folder);
                *laptop.own_pane = Some(laptop.herdr.add_tab("w9", "pr-9", &folder, true));
            };

            let (answers, _) = answers_of(TOPSECRET, cwd, &[], &[("alpha", retire.clone())]);

            let said = &answers[0].2;
            assert!(said.contains(&format!("is in <root>/{cut})")), "{said}");
        }
    }

    #[test]
    fn a_config_no_one_can_parse_gets_the_same_answer_whatever_a_private_herd_is_called() {
        let answers = |herd: &'static str| {
            let add = json!({"verb": "add", "template": "pr", "params": ["12"], "dry_run": true, "ready_timeout": 1});
            let break_config = |laptop: Laptop| {
                // Only a paired machine must read its config.toml to add.
                let paired = laptop.root.join("config/authority");
                std::fs::create_dir_all(&paired).unwrap();
                let client = json!({"url": "https://desk:7443"}).to_string();
                std::fs::write(paired.join("client.json"), client).unwrap();
                let config = "host = \"laptop\"\nhots = 1\n[shepherd]\nself_restart_quiet = 99\n";
                std::fs::write(laptop.root.join("config/config.toml"), config).unwrap();
            };
            let private = Private { herd, ..TOPSECRET };
            answers_of(private, break_config, &[], &[("alpha", add)]).0
        };

        let expected = answers("topsecret");

        assert!(
            expected[0].2.contains("config.toml: it can't be used"),
            "{expected:#?}"
        );
        for herd in ["host", "minutes", "expected", "one", "authority", "machine"] {
            assert_eq!(answers(herd), expected, "{herd}");
        }
    }

    #[test]
    fn an_answer_cuts_a_private_name_its_request_holds_in_a_key_its_verb_doesnt_read() {
        let mut retire = json!({"verb": "retire", "member": "pr-9", "close": true, "force": true});
        for (key, words) in [
            ("text", json!("alice my-1 topsecret")),
            ("template", json!("my-1")),
            ("params", json!(["my-1"])),
        ] {
            retire[key] = words;
        }

        let (answers, _) = answers_beside(TOPSECRET, &[], &[("alpha", retire)]);

        let said = &answers[0].2;
        assert!(said.contains("pane belongs to [private]"), "{said}");
    }
    #[test]
    fn an_answer_cuts_a_private_herds_name_an_agent_in_the_members_pane_has() {
        let retire = json!({"verb": "retire", "member": "pr-9", "close": true, "force": true});
        let arrange = |laptop: Laptop| {
            let pane = laptop.herdr.add_tab("w9", "pr-9", laptop.repo, false);
            let herdr = std::mem::replace(laptop.herdr, FakeHerdr::new(&[]));
            *laptop.herdr = herdr.with_live_agent(Some("topsecret"), None, &pane);
            *laptop.own_pane = Some(pane);
        };

        let (answers, _) = answers_of(TOPSECRET, arrange, &[], &[("alpha", retire)]);

        let said = &answers[0].2;
        assert!(said.contains("pane hosts agent [private]"), "{said}");
    }

    #[test]
    fn an_answer_cuts_a_private_folder_of_the_repo_this_machine_gives_a_followed_herd() {
        let add = json!({"verb": "add", "template": "pr", "params": ["12"], "dry_run": true, "ready_timeout": 1});
        let arrange = |laptop: Laptop| {
            let repo = laptop.root.join("topsecret/app");
            let config = format!(
                "authority = \"https://desk:7443\"\nhost = \"laptop\"\n[repos]\nalpha = {repo:?}\n"
            );
            std::fs::write(laptop.root.join("config/config.toml"), config).unwrap();
        };

        let (answers, _) = answers_of(TOPSECRET, arrange, &[], &[("alpha", add)]);

        let said = &answers[0].2;
        assert!(
            said.contains("alpha's repo <root>/[private]/app isn't on"),
            "{said}"
        );
    }
}
