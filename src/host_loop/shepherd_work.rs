//! What the publisher of a herd says its shepherd does with a message it read
//! on this machine (D515): that it works on it, and that it stopped without a
//! reply. Each is said once a message, so that nothing else of what a
//! shepherd does, a private herd's work included, goes up.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::authority::Authority;
use crate::context::{SHEPHERD, shepherd_named};
use crate::herd_log::{HerdLog, LogError};
use crate::herdr::{Agent, AgentStatus, Herdr};
use crate::host_loop::requests::Writer;
use crate::process::Procs;
use crate::shepherd_mail::{self, STOPPED, WORKING};
use crate::shepherd_pane::{Live, Sighting, sight};

/// What a herd's shepherd does, as far as this machine can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Does {
    Works,
    /// At its prompt, on a dialog, or gone.
    Rests,
    /// Its record can't be read, or it runs in another herdr.
    Untold,
}

/// A herd's shepherd as last seen, and its pane in this machine's herdr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub does: Does,
    pub pane: Option<String>,
}

impl Seen {
    const UNTOLD: Seen = Seen {
        does: Does::Untold,
        pane: None,
    };
}

/// Finds a herd's shepherd among herdr's agents.
pub type Look<'a> = dyn Fn(&str, &[Agent]) -> Seen + 'a;

/// Looks for the shepherd that `herd`'s file on this machine names.
pub fn look(
    authority: &dyn Authority,
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    herd: &str,
    agents: &[Agent],
) -> Seen {
    let Some(key) = crate::herd::shepherd_key_in(authority.herds(), herd) else {
        return Seen::UNTOLD;
    };
    let name = shepherd_named(key.as_deref());
    let record = authority.shepherd();
    let named = (name != SHEPHERD).then(|| record.of(&name));
    let record = named.as_deref().unwrap_or(record);
    match sight(agents, &|| herdr.socket(), procs, record) {
        Ok(Sighting::Told(Live::Here(pane))) => {
            let agent = agents.iter().find(|a| a.pane_id == pane);
            let works = agent.is_some_and(|a| a.status == AgentStatus::Working);
            Seen {
                does: if works { Does::Works } else { Does::Rests },
                pane: Some(pane),
            }
        }
        Ok(Sighting::Told(Live::Gone)) => Seen {
            does: Does::Rests,
            pane: None,
        },
        Ok(Sighting::Told(Live::Elsewhere(_)) | Sighting::InShell { .. }) | Err(_) => Seen::UNTOLD,
    }
}

/// How long a shepherd rests before it is said to have stopped.
#[derive(Clone, Copy)]
struct Waits {
    /// One not seen working yet: its watch has just ended to wake it.
    before: Duration,
    /// One that worked: herdr may show a moment's rest within a turn.
    after: Duration,
}

const WAITS: Waits = Waits {
    before: Duration::from_secs(30),
    after: Duration::from_secs(10),
};

/// How long until an authority that refused an event is tried again, as it may be updated.
const RETRY: Duration = Duration::from_secs(10 * 60);

/// Says what the shepherds of a mirror's herds do.
pub struct ShepherdWork<'a> {
    look: Box<Look<'a>>,
    waits: Waits,
    /// herdr's latest answer.
    agents: RefCell<Option<Vec<Agent>>>,
    herds: RefCell<BTreeMap<String, Watched>>,
    /// When the authority last refused one.
    refused: Cell<Option<Instant>>,
}

/// One herd's, since this host started.
struct Watched {
    seen: Seen,
    /// Read before this host began, with nothing said of it: whether the
    /// shepherd's turn now is the one that read it can't be told.
    old: BTreeSet<u64>,
    /// Since when the shepherd has rested on each message.
    resting: BTreeMap<u64, Instant>,
    /// Sent already, for an authority that takes them but whose fold leaves them out.
    sent: BTreeSet<(u64, &'static str)>,
}

impl<'a> ShepherdWork<'a> {
    pub fn new(look: Box<Look<'a>>) -> Self {
        ShepherdWork {
            look,
            waits: WAITS,
            agents: RefCell::default(),
            herds: RefCell::default(),
            refused: Cell::default(),
        }
    }

    /// Without waiting before a resting shepherd is said to have stopped.
    #[cfg(test)]
    pub fn at_once(self) -> Self {
        let waits = Waits {
            before: Duration::ZERO,
            after: Duration::ZERO,
        };
        ShepherdWork { waits, ..self }
    }

    /// Appends what `herd`'s log, holding `folded`, doesn't say yet of its
    /// shepherd's work, as `writer` on the machine `here`, once `check` lets
    /// it be published. `agents` is herdr's answer when this pass has one.
    /// Returns the shepherd's pane, to subscribe to.
    #[allow(clippy::too_many_arguments)] // each of the pass's own
    pub fn tell(
        &self,
        log: &dyn HerdLog,
        writer: &Writer,
        here: Option<&str>,
        herd: &str,
        folded: &Value,
        agents: Option<&[Agent]>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<String>> {
        if let Some(agents) = agents {
            *self.agents.borrow_mut() = Some(agents.to_vec());
        }
        let (pane, due) = self.due(here, herd, folded, agents.is_some(), Instant::now());
        if (self.refused.get()).is_some_and(|at| at.elapsed() < RETRY) {
            return Ok(pane);
        }
        for (message, kind) in due {
            check()?;
            let id = writer.id(&format!("{}-{message}", kind.replace('.', "-")));
            let at = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
            let body = json!({"kind": kind, "message": message, "at": at});
            match log.append(herd, &id, body) {
                // One reused landed with another time, its answer lost.
                Ok(_) | Err(LogError::WriteIdReused(_)) => {
                    if let Some(watched) = self.herds.borrow_mut().get_mut(herd) {
                        watched.sent.insert((message, kind));
                    }
                }
                Err(e) if e.forbidden() => {
                    if self.refused.replace(Some(Instant::now())).is_none() {
                        eprintln!(
                            "loopherd: warning: the authority doesn't take whether a shepherd is \
                             working on a message yet, so its pages don't show it; update it ({e})"
                        );
                    }
                    break;
                }
                Err(e) => return Err(anyhow!(e)),
            }
        }
        Ok(pane)
    }

    /// The shepherd's pane, and each message something is now due of, with its
    /// kind. `fresh` says that herdr's answer is this pass's.
    fn due(
        &self,
        here: Option<&str>,
        herd: &str,
        folded: &Value,
        fresh: bool,
        now: Instant,
    ) -> (Option<String>, Vec<(u64, &'static str)>) {
        let open = shepherd_mail::unanswered(folded, here);
        let mut herds = self.herds.borrow_mut();
        // A log begun anew numbers its messages from 1 again.
        if folded.is_null() {
            herds.remove(herd);
        }
        let watched = herds.entry(herd.to_string()).or_insert_with(|| Watched {
            seen: Seen::UNTOLD,
            old: { open.iter() }
                .filter_map(|&(message, works)| (!works).then_some(message))
                .collect(),
            resting: BTreeMap::new(),
            sent: BTreeSet::new(),
        });
        // Its Claude may have ended since, which herdr needn't push.
        if (fresh || !open.is_empty())
            && let Some(agents) = &*self.agents.borrow()
        {
            watched.seen = (self.look)(herd, agents);
        }
        let mut due = vec![];
        for &(message, works) in &open {
            if watched.old.contains(&message) {
                continue;
            }
            let kind = match (watched.seen.does, works) {
                (Does::Works, _) => {
                    watched.resting.remove(&message);
                    (!works).then_some(WORKING)
                }
                (Does::Untold, false) => None,
                (Does::Rests | Does::Untold, _) => {
                    let since = *watched.resting.entry(message).or_insert(now);
                    let wait = match works {
                        true => self.waits.after,
                        false => self.waits.before,
                    };
                    (now.duration_since(since) >= wait).then_some(STOPPED)
                }
            };
            due.extend(kind.map(|kind| (message, kind)));
        }
        due.retain(|said| !watched.sent.contains(said));
        let is_open = |message: &u64| open.iter().any(|(open, _)| open == message);
        watched.resting.retain(|message, _| is_open(message));
        watched.sent.retain(|(message, _)| is_open(message));
        (watched.seen.pane.clone(), due)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;
    use crate::authority::EmbeddedAuthority;
    use crate::herd_log::{Appended, Event, InProcessLog, Snapshot};
    use crate::herd_state;
    use crate::herdr::fake::{FakeHerdr, FakeSubscriber};
    use crate::host_loop::HostLoop;
    use crate::host_loop::mirror::Mirror;
    use crate::host_loop::requests::People;
    use crate::process::ProcFs;

    /// Herd alpha, which the device `desk` publishes to a cloud, whose log
    /// holds olive's message, claimed by the shepherd on `desk`.
    struct Ground {
        dir: tempfile::TempDir,
        authority: EmbeddedAuthority,
        log: InProcessLog,
        herdr: FakeHerdr,
        /// The message's `seq`.
        message: u64,
    }

    const SHEPHERDS_PANE: &str = "w1:p5";

    fn ground() -> Ground {
        let dir = tempfile::tempdir().unwrap();
        let config = "host = \"desk\"\n";
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let authority = EmbeddedAuthority::at(dir.path());
        let herds = authority.herds();
        herds
            .create("alpha", "repo = \"/src/app\"\n", &[], &|| Ok(()))
            .unwrap();
        let herdr =
            FakeHerdr::new(&[("w1", "desk")]).with_live_agent(Some(SHEPHERD), None, SHEPHERDS_PANE);
        let mut ground = Ground {
            dir,
            authority,
            log: InProcessLog::new(herd_state::fold),
            herdr,
            message: 0,
        };
        ground.mirror(&ground.log).pass(None);
        ground.message = ground.sent();
        ground
    }

    impl Ground {
        fn append(&self, id: &str, body: Value) -> u64 {
            match self.log.append("alpha", id, body).unwrap() {
                Appended::New(seq) => seq,
                Appended::Duplicate(seq) => panic!("{id} is {seq} already"),
            }
        }

        /// Another message of olive's, not claimed yet.
        fn sent(&self) -> u64 {
            let next = self.log.snapshot("alpha").unwrap().cursor + 1;
            let body = json!({"kind": shepherd_mail::SENT, "from": "olive", "at": "T0", "about": null, "text": "hi"});
            self.append(&format!("authority:shepherd-message-{next}"), body)
        }

        fn claimed_on(&self, host: &str) {
            let body = json!({"kind": shepherd_mail::CLAIMED, "message": self.message, "host": host, "at": "T1"});
            self.append(&format!("desk-shepherd-claimed-{}", self.message), body);
        }

        fn replied(&self) {
            let body = json!({
                "kind": shepherd_mail::REPLIED, "message": self.message, "from": SHEPHERD,
                "host": "desk", "at": "T2", "text": "ok",
            });
            self.append(&format!("desk-shepherd-replied-{}", self.message), body);
        }

        fn work(&self) -> ShepherdWork<'_> {
            ShepherdWork::new(Box::new(|herd, agents| {
                look(&self.authority, &self.herdr, &ProcFs, herd, agents)
            }))
        }

        fn mirror<'a>(&'a self, log: &'a dyn HerdLog) -> Mirror<'a> {
            let desk = Writer::Device("desk".into());
            Mirror::new(&self.authority, log, self.dir.path(), desk)
                .with_shepherds(self.work().at_once())
        }

        /// What passes of `mirror` say of the shepherd's work, after herdr shows it as `status`.
        fn shows(&self, mirror: &Mirror, status: AgentStatus) -> Vec<String> {
            self.herdr.set_status(SHEPHERD, status);
            self.passes(mirror)
        }

        fn passes(&self, mirror: &Mirror) -> Vec<String> {
            let before = self.log.snapshot("alpha").unwrap().cursor;
            let agents = self.herdr.agents().unwrap();
            for agents in [Some(&agents[..]), None, None] {
                let pass = mirror.pass(agents);
                assert!(pass.failed.is_empty(), "{:?}", pass.failed);
                let listed = self.herdr.agents().unwrap();
                let panes: Vec<String> = listed.into_iter().map(|a| a.pane_id).collect();
                assert_eq!(
                    pass.panes["alpha"], panes,
                    "herdr is asked to push its changes"
                );
            }
            let events = self.log.read_after("alpha", before).unwrap();
            events.into_iter().map(|e| e.write_id).collect()
        }

        fn said(&self, what: &str) -> Vec<String> {
            vec![format!("desk-shepherd-{what}-{}", self.message)]
        }

        fn folded(&self) -> Value {
            let state = self.log.snapshot("alpha").unwrap().state;
            state["shepherd_messages"][0]["work"]["state"].clone()
        }
    }

    const NOTHING: Vec<String> = vec![];

    #[test]
    fn a_shepherd_that_works_then_goes_idle_without_replying_is_said_once_each() {
        let ground = ground();
        let mirror = ground.mirror(&ground.log);
        assert_eq!(ground.shows(&mirror, AgentStatus::Working), NOTHING);
        ground.claimed_on("desk");

        assert_eq!(ground.passes(&mirror), ground.said("working"));
        assert_eq!(ground.folded(), "working");
        assert_eq!(
            ground.shows(&mirror, AgentStatus::Idle),
            ground.said("stopped")
        );
        assert_eq!(ground.folded(), "stopped");
        // A later turn may be about anything, a private herd's included.
        assert_eq!(ground.shows(&mirror, AgentStatus::Working), NOTHING);
        assert_eq!(ground.shows(&mirror, AgentStatus::Idle), NOTHING);
    }

    #[test]
    fn a_shepherd_that_is_gone_is_said_to_have_stopped_working_or_not() {
        for worked in [true, false] {
            let ground = ground();
            let mirror = ground.mirror(&ground.log);
            assert_eq!(ground.passes(&mirror), NOTHING);
            if worked {
                ground.claimed_on("desk");
                assert_eq!(
                    ground.shows(&mirror, AgentStatus::Working),
                    ground.said("working")
                );
            }
            ground.herdr.remove_agent(SHEPHERD);
            if !worked {
                ground.claimed_on("desk");
            }
            assert_eq!(ground.passes(&mirror), ground.said("stopped"), "{worked}");
        }
    }

    #[test]
    fn a_shepherd_that_replied_or_read_it_on_another_machine_is_said_nothing_of() {
        for elsewhere in [true, false] {
            let ground = ground();
            let mirror = ground.mirror(&ground.log);
            assert_eq!(ground.passes(&mirror), NOTHING);
            ground.claimed_on(if elsewhere { "laptop" } else { "desk" });
            if !elsewhere {
                ground.replied();
            }
            assert_eq!(ground.shows(&mirror, AgentStatus::Working), NOTHING);
            assert_eq!(ground.shows(&mirror, AgentStatus::Idle), NOTHING);
        }
    }

    #[test]
    fn a_restarted_host_ends_work_it_said_and_begins_none_on_a_message_read_before() {
        let ground = ground();
        ground.claimed_on("desk");
        let restarted = ground.mirror(&ground.log);
        assert_eq!(ground.shows(&restarted, AgentStatus::Working), NOTHING);
        assert_eq!(ground.shows(&restarted, AgentStatus::Idle), NOTHING);

        let id = format!("desk-shepherd-working-{}", ground.message);
        ground.append(
            &id,
            json!({"kind": WORKING, "message": ground.message, "at": "T2"}),
        );
        let restarted = ground.mirror(&ground.log);
        assert_eq!(ground.shows(&restarted, AgentStatus::Working), NOTHING);
        assert_eq!(
            ground.shows(&restarted, AgentStatus::Idle),
            ground.said("stopped")
        );
    }

    #[test]
    fn a_resting_shepherd_has_30_seconds_to_begin_and_10_to_go_on() {
        let ground = ground();
        let work = ground.work();
        let start = Instant::now();
        let due = |status: AgentStatus, secs: u64| {
            ground.herdr.set_status(SHEPHERD, status);
            *work.agents.borrow_mut() = Some(ground.herdr.agents().unwrap());
            let state = ground.log.snapshot("alpha").unwrap().state;
            let now = start + Duration::from_secs(secs);
            let (pane, due) = work.due(Some("desk"), "alpha", &state, true, now);
            assert_eq!(pane.as_deref(), Some(SHEPHERDS_PANE));
            let kinds = due.into_iter().map(|(message, kind)| {
                assert_eq!(message, ground.message);
                kind
            });
            kinds.collect::<Vec<_>>()
        };
        let none: Vec<&str> = vec![];
        assert_eq!(due(AgentStatus::Idle, 0), none);
        ground.claimed_on("desk");
        assert_eq!(due(AgentStatus::Idle, 1), none);
        assert_eq!(due(AgentStatus::Idle, 30), none);
        assert_eq!(due(AgentStatus::Idle, 31), [STOPPED]);
        assert_eq!(due(AgentStatus::Working, 32), [WORKING]);
        let id = format!("desk-shepherd-working-{}", ground.message);
        ground.append(
            &id,
            json!({"kind": WORKING, "message": ground.message, "at": "T2"}),
        );
        assert_eq!(due(AgentStatus::Blocked, 40), none);
        assert_eq!(due(AgentStatus::Blocked, 49), none);
        // Within one turn, so the wait begins again.
        assert_eq!(due(AgentStatus::Working, 50), none);
        assert_eq!(due(AgentStatus::Idle, 51), none);
        assert_eq!(due(AgentStatus::Idle, 60), none);
        assert_eq!(due(AgentStatus::Idle, 61), [STOPPED]);
    }

    /// A log on an authority from before these kinds, which refuses them or takes them and folds nothing.
    struct Older<'a> {
        log: &'a InProcessLog,
        refuses: bool,
        asked: AtomicUsize,
    }

    impl HerdLog for Older<'_> {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            if ![WORKING, STOPPED].contains(&body["kind"].as_str().unwrap()) {
                return self.log.append(herd, write_id, body);
            }
            self.asked.fetch_add(1, Ordering::SeqCst);
            match self.refuses {
                true => Err(LogError::Transport("forbidden: only the authority".into())),
                false => Err(LogError::WriteIdReused(write_id.into())),
            }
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
    fn an_authority_that_refuses_or_ignores_them_is_asked_once_and_gets_all_else() {
        for refuses in [true, false] {
            let ground = ground();
            let older = Older {
                log: &ground.log,
                refuses,
                asked: AtomicUsize::new(0),
            };
            let mirror = ground.mirror(&older);
            assert_eq!(ground.passes(&mirror), NOTHING);
            ground.claimed_on("desk");
            assert_eq!(ground.shows(&mirror, AgentStatus::Working), NOTHING);
            assert_eq!(older.asked.load(Ordering::SeqCst), 1, "{refuses}");

            let paused = ground.authority.paused();
            paused.write("alpha", "2026-12-29T10:00:00Z", None).unwrap();
            let told = ground.passes(&mirror);
            assert_eq!(told.len(), 1, "{told:?}");
            assert!(told[0].starts_with("desk-sync-"), "{told:?}");
        }
    }

    #[test]
    fn a_running_host_says_that_the_named_shepherd_of_a_herd_works() {
        let ground = ground();
        let named = "repo = \"/src/app\"\nshepherd = \"caelum\"\n";
        let herds = ground.authority.herds();
        herds.create("beta", named, &[], &|| Ok(())).unwrap();
        let herdr = FakeHerdr::new(&[("w1", "desk")])
            .with_agent_in(SHEPHERD, AgentStatus::Idle)
            .with_live_agent(Some("shepherd-caelum"), None, SHEPHERDS_PANE);
        herdr.set_status("shepherd-caelum", AgentStatus::Working);
        let log = InProcessLog::new(herd_state::fold);
        let paths = crate::herd::Paths::under(ground.dir.path());
        let host = HostLoop {
            log: &log,
            hosting: None,
            label: Writer::Authority,
            desk: crate::test_fakes::desk(ground.authority.clone(), &paths, &herdr, People::Local),
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            places: None,
            request_poll: Duration::from_millis(10),
            sharing: None,
        };
        let state = || log.snapshot("beta").map(|s| s.state).unwrap_or_default();
        let until = |done: &dyn Fn(&Value) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done(&state()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                until(&|state| !state["herd"].is_null());
                let sent = json!({"kind": shepherd_mail::SENT, "from": "olive", "at": "T0", "about": null, "text": "hi"});
                let sent = log.append("beta", "authority:shepherd-message-1", sent);
                // Seen waiting by a pass, or it may be one read before this host began.
                let paused = ground.authority.paused();
                paused.write("beta", "2026-12-29T10:00:00Z", None).unwrap();
                until(&|state| !state["paused"].is_null());
                if let Ok(Appended::New(seq)) = sent {
                    let claimed = json!({"kind": shepherd_mail::CLAIMED, "message": seq, "host": "desk", "at": "T1"});
                    let _ = log.append("beta", "authority:shepherd-claimed-9", claimed);
                }
                until(&|state| !state["shepherd_messages"][0]["work"].is_null());
                stop.store(true, Ordering::SeqCst);
            });
            host.run(stop.clone());
        });

        let state = state();
        let work = &state["shepherd_messages"][0]["work"];
        assert_eq!(work["state"], "working", "{state}");
    }

    #[test]
    fn a_shepherd_whose_record_places_it_nowhere_here_is_gone_and_an_unreadable_file_tells_nothing()
    {
        let ground = ground();
        let seen = |herd: &str| look(&ground.authority, &ground.herdr, &ProcFs, herd, &[]);
        let gone = Seen {
            does: Does::Rests,
            pane: None,
        };
        assert_eq!(seen("alpha"), gone);
        assert_eq!(seen("no-such-herd"), Seen::UNTOLD);
    }
}
