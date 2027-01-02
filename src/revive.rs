//! `loopherd revive`: bring ledger agents back after a restart or closed tab.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use crate::authority::{Handoffs, Locks};
use crate::broker::{self, LockHeld, RestartBroker, RestartRunning, StartBroker};
use crate::herd::Paths;
use crate::herdr::events::PaneNotFound;
use crate::herdr::{
    Agent, AgentBlocked, AgentNotReady, AgentStatus, Herdr, NoSession, Pane, StartOutcome,
    Workspace, session_limit, wait_for_session, wait_for_shell_prompt,
};
use crate::ledger::{AgentRecord, Ledger, Process};
use crate::lock::Lock;
use crate::pane_sight::PaneSight;
use crate::process::{Procs, is_herdr};
use crate::prompt::ensure_submitted;
use crate::report::{Body, Entry, Mailboxes};
use crate::restart;
use crate::sandbox::{self, LiveLaunch, Probe};
use crate::subagent_view::{ShowsSubagentView, TEXT_REACHES_SUBAGENT, ensure_main_view};
use crate::watch::WatchLocks;
use crate::worker_sandbox;
use crate::worktree::{same_dir, worktree_path};

/// Sent to a lead whose watch isn't running: after a restart nothing else wakes it (D17).
pub const REARM_PROMPT: &str = "You were revived after a restart, so your \
`loopherd watch` is no longer running. Run `loopherd status` and \
`loopherd reports --all --tail 40` (for a fuller history, `--since <time>` \
or plain `--all`), then read the skill's Lead section \
(`loopherd --skill --section lead`, not the whole skill) and re-arm your \
watch as it says.";

/// How long revive waits for a broker it restarts to answer its request in flight: a
/// feed's may take hours, holding up every lead after it. A restart given up on is owed.
const RESTART_WITHIN: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct ReviveRequest {
    /// Only this entry.
    pub name: Option<String>,
    pub dry_run: bool,
    /// How long to wait for herdr's own resume to settle.
    pub settle_timeout: Duration,
    pub poll_interval: Duration,
    pub start_timeout: Duration,
    pub mailboxes: std::sync::Arc<dyn Mailboxes>,
    /// The watches' locks on this host, which a lead's re-arm probes.
    pub watch_locks: WatchLocks,
    /// How long to wait for another revive to finish before giving up.
    pub lock_timeout: Duration,
    /// Holds the lock that runs one revive at a time.
    pub locks: std::sync::Arc<dyn Locks + Send>,
    /// Run by herdr's startup hook, with the socket herdr gave it: only entries
    /// recorded on it, and a note of its line in each lead's mailbox unless its
    /// watch runs or it stayed alive through a live handoff, inside its sandbox.
    pub startup: Option<PathBuf>,
    /// The herdr server that ran the startup hook: the hook's parent.
    pub server: Option<u32>,
    /// Where a lead's herd file is read and its sandbox settings written.
    pub paths: Paths,
    pub sandbox: Probe,
    pub broker: StartBroker,
    /// Run instead of `broker` for a lead whose recorded `PATH` revive
    /// changed, or whose broker restart is owed, so a broker already running takes it on.
    pub restart_broker: RestartBroker,
    /// Only start the brokers of alive leads: resume, prompt and note nothing.
    pub brokers_only: bool,
    /// The human vouches that the workspace under the entry's recorded ID is
    /// its own, so an entry with no recorded socket resumes there whatever its label.
    pub same_workspace: bool,
    /// Sends SIGTERM to a lead's stale watch.
    pub terminate: fn(u32) -> Result<()>,
    /// The check `terminate` runs before it signals, so a dry run can report a refusal.
    pub signalable: fn() -> Result<()>,
    /// The short id of the background Claude Code session holding a session, if one runs.
    pub backgrounded: crate::broker::Backgrounded,
    /// The handoffs a lead's re-arm checks for one waiting; revive never moves them.
    pub handoffs: std::sync::Arc<dyn Handoffs + Send>,
}

/// One line per entry, and whether any entry failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Revived {
    pub lines: Vec<String>,
    pub failed: bool,
}

impl Revived {
    pub fn report(&self) -> (String, i32) {
        (self.lines.join("\n"), i32::from(self.failed))
    }
}

/// Brings back each ledger entry, taking its session as `live` resolves it,
/// so a session Claude continued elsewhere is matched and resumed there.
pub fn revive(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    ledger: &mut dyn Ledger,
    req: &ReviveRequest,
    live: &dyn Fn(&str) -> String,
) -> Result<Revived> {
    // A second revive, such as herdr's startup hook beside a manual one, waits,
    // then finds what the first started alive.
    let _only_revive = req.locks.revive(req.lock_timeout)?;
    let began = SystemTime::now();
    let mut agents = settled_agents(herdr, req).context("settle")?;
    // Shared, so leads herdr hasn't resumed for want of a client wait it out once;
    // started at the first wait, so entries before it don't spend it.
    let unstarted_by = std::cell::OnceCell::new();
    // Shared too: restored Claudes boot side by side, so one lead's wait is every lead's.
    let boot_wait_left = std::cell::Cell::new(req.settle_timeout);
    // herdr may still list a continued session under its old id.
    for agent in &mut agents {
        agent.session_id = agent.session_id.take().map(|s| live(&s));
    }
    let here = req.startup.clone().or_else(|| herdr.socket());
    let mut revived = Revived::default();
    let mut startup_warnings = vec![];
    let handoff = match (&req.startup, req.server) {
        (Some(_), Some(server)) if !req.brokers_only => {
            Handoff::read(herdr, procs, server, &mut startup_warnings)
        }
        _ => None,
    };
    revived
        .lines
        .extend(startup_warnings.iter().map(|w| format!("warning: {w}")));
    let mut entries = ledger.entries()?;
    if let Some(name) = &req.name {
        let only = entries
            .remove(name)
            .ok_or_else(|| anyhow!("{name} is not in the ledger"))?;
        crate::retire::refuse_hosted_elsewhere(&only, ledger.host())?;
        entries = BTreeMap::from([(name.clone(), only)]);
    }
    entries.retain(|_, r| r.hosted_elsewhere(ledger.host()).is_none());
    if let Some(here) = &req.startup {
        entries.retain(|_, r| r.socket.as_ref() == Some(here));
    }
    let joined = (ledger.joined()).then(|| ledger.host().unwrap_or_default().to_string());
    let probed = std::cell::RefCell::new(BTreeMap::new());
    let mut unseen = vec![];
    for mut record in entries.into_values() {
        let repo = record.repo.clone();
        let probe = || {
            (probed.borrow_mut().entry(repo.clone()))
                .or_insert_with(|| (req.sandbox)(&repo))
                .clone()
        };
        if !record.retired {
            record.session_id = record.session_id.map(|s| live(&s));
        }
        let mut warnings = vec![];
        let kept_path = || {
            sandbox::Lead::kept(&req.paths, &record.name)
                .ok()
                .flatten()
                .and_then(|lead| lead.path)
                .filter(|path| !path.is_empty())
        };
        let path_before = kept_path();
        let mut claim = match record.is_lead() && !record.retired && !req.brokers_only {
            true => claim_restart(req, &record.name).unwrap_or_else(|error| {
                warnings.push(format!(
                    "can't tell whether it's being restarted: {error:#}"
                ));
                Claim::Free { _held: None }
            }),
            false => Claim::Free { _held: None },
        };
        let mut outcome = revive_one(
            herdr,
            req,
            &probe,
            here.as_deref(),
            &agents,
            &record,
            joined.as_deref(),
            &mut warnings,
        );
        let mut awaited = None;
        if let Outcome::Started {
            pane_id,
            tab_id,
            workspace_id,
            workspace_label,
            session_id,
            unsandboxed,
            sockets_unblocked,
            lead_args,
            session_wait,
            ..
        } = &outcome
        {
            let now = SystemTime::now();
            let restarted = ledger.update(&record.name, &mut |current| {
                if let (Some(here), Some(there)) = (&here, &current.socket)
                    && !same_dir(here, there)
                {
                    bail!(
                        "recorded on {} since revive read the ledger; \
                         its resumed session is left running in pane {pane_id}",
                        there.display()
                    );
                }
                // The new Claude's hook may have claimed it during the start, but only in the
                // recorded pane: in another, a hook can't match the entry until this update.
                if current.process == record.process || current.pane_id != *pane_id {
                    current.process = None;
                }
                if current.pane_id != *pane_id {
                    current.env_pane_id = None;
                    current.env_pane_shell = None;
                }
                current.pane_id = pane_id.clone();
                current.tab_id = Some(tab_id.clone());
                current.workspace = workspace_id.clone();
                current.workspace_label = Some(workspace_label.clone());
                current.session_id = session_id
                    .clone()
                    .or(current.session_id.take())
                    .map(|s| live(&s));
                current.socket = current.socket.take().or_else(|| here.clone());
                current.unsandboxed = unsandboxed.clone();
                current.sockets_unblocked = sockets_unblocked.clone();
                if current.attended.is_some() {
                    current.restarted_at = Some(humantime::format_rfc3339_nanos(now).to_string());
                }
                if let Some(args) = lead_args {
                    current.claude_args = args.clone();
                }
                Ok(())
            });
            match restarted {
                Ok(saved) => {
                    if let Some((agent, limit)) = session_wait {
                        awaited = Some(Unseen {
                            name: record.name.clone(),
                            pane_id: pane_id.clone(),
                            recorded: saved.session_id.clone(),
                            agent: agent.clone(),
                            limit: *limit,
                        });
                    }
                    if saved.socket.is_none() {
                        warnings.push(
                            "herdr didn't say which socket it serves and none is recorded; \
                             set HERDR_SOCKET_PATH and revive it again, or its stops and reports can't be matched to it"
                                .into(),
                        );
                    }
                    // It runs the session recorded, not one an unseen /clear left it in.
                    if let Err(e) = restart::forget_clear(&*req.mailboxes, &record.name) {
                        warnings.push(format!("a timed-out restart's /clear stays noted: {e:#}"));
                    }
                    match ledger.started(&*req.mailboxes, &record.name, now, true) {
                        Ok(uncleared) => warnings.extend(uncleared),
                        Err(e) => warnings.push(format!("no start entry in its mailbox: {e:#}")),
                    }
                }
                Err(error) => {
                    outcome = Outcome::Failed {
                        step: "ledger",
                        error,
                    };
                }
            }
        }
        let mut waiting = None;
        let restarting = match &mut claim {
            Claim::Running => Some(Restarting::Running),
            // Taken only now, so a waiter can restart a waiting handoff while revive resumes the lead.
            Claim::Waiter { held } => match restart_lock(req, &record.name) {
                Ok(None) => Some(Restarting::Running),
                Ok(Some(lock)) => {
                    *held = (!req.dry_run).then_some(lock);
                    if restarted(req, &record.name, began, &mut warnings) {
                        Some(Restarting::Done)
                    } else {
                        waiting =
                            restart::handoff_waiting(&*req.mailboxes, &*req.handoffs, &record.name)
                                .ok();
                        if waiting == Some(true) {
                            // Its waiter restarts it, so it mustn't find the lock busy.
                            *held = None;
                        }
                        None
                    }
                }
                Err(error) => {
                    warnings.push(format!(
                        "can't tell whether it's being restarted: {error:#}"
                    ));
                    None
                }
            },
            Claim::Free { .. } if record.is_lead() && !req.brokers_only => {
                restarted(req, &record.name, began, &mut warnings).then_some(Restarting::Done)
            }
            Claim::Free { .. } => None,
        };
        let mut launch = None;
        let handoff_warnings = match (req.brokers_only, restarting, outcome.rearm_mut()) {
            (true, ..) => vec![],
            (false, Some(restarting), Some(rearm)) => {
                *rearm = Rearm::Restarting {
                    restarting,
                    would: req.dry_run,
                };
                vec![]
            }
            (false, ..) => rearm_lead(
                herdr,
                procs,
                &*ledger,
                req,
                &record,
                handoff.as_ref(),
                &unstarted_by,
                &boot_wait_left,
                waiting,
                &mut outcome,
                &mut launch,
            ),
        };
        drop(claim);
        let line = outcome.line(&record, launch.as_ref());
        let unsandboxed = matches!(launch, Some(LiveLaunch::Unsandboxed { .. }));
        // Nobody reads a startup hook's output, so a lead's line goes to the
        // shepherd's next watch unless its own watch already runs in its sandbox.
        let noted = req.startup.is_some()
            && !req.brokers_only
            && !req.dry_run
            && record.is_lead()
            && !record.retired;
        // The shepherd reads leads' mailboxes, so startup warnings reach it there.
        let warned = startup_warnings.iter().chain(&handoff_warnings);
        for text in warned
            .filter(|_| noted)
            .map(|w| format!("herdr's startup revive: warning: {w}"))
        {
            let note = Entry::new(SystemTime::now(), Body::Note { text });
            if let Err(e) = req.mailboxes.append(&record.name, &note) {
                warnings.push(format!("no note in its mailbox: {e:#}"));
            }
        }
        warnings.extend(handoff_warnings);
        let path_changed = kept_path() != path_before;
        let restart = path_changed || broker::restart_owed(&req.paths, &record.name);
        // A running restart refuses a second, and leaves this one owed if it fails.
        let restarting = path_changed && broker::restart_under_way(&req.paths, &record.name);
        if record.is_lead()
            && !record.retired
            && !req.dry_run
            && !restarting
            && !matches!(outcome, Outcome::Refused(_))
            && !elsewhere(here.as_deref(), &record)
            && (!req.brokers_only || matches!(outcome, Outcome::Alive { .. }))
            && let Err(e) = match restart {
                true => (req.restart_broker)(&req.paths, &record.name, RESTART_WITHIN),
                false => (req.broker)(&req.paths, &record.name).map(|_| ()),
            }
            && !e.is::<RestartRunning>()
        {
            warnings.push(match e.downcast_ref::<LockHeld>() {
                _ if restart => format!(
                    "its broker wasn't restarted onto its PATH, which a later revive retries: {e:#}"
                ),
                Some(held) => format!(
                    "its broker didn't start, as {}, which revive doesn't stop: {e:#}",
                    held.holder()
                ),
                None => format!("its broker didn't start: {e:#}"),
            });
            revived.failed = true;
        }
        if noted
            && (unsandboxed
                || !matches!(
                    outcome.rearm(),
                    Some(Rearm::WatchRunning | Rearm::HandedOff)
                ))
        {
            let text = format!("herdr's startup revive: {line}");
            let note = Entry::new(SystemTime::now(), Body::Note { text });
            if let Err(e) = req.mailboxes.append(&record.name, &note) {
                warnings.push(format!("no note in its mailbox: {e:#}"));
            }
        }
        revived.lines.extend(
            warnings
                .iter()
                .map(|w| format!("warning {}: {w}", record.name)),
        );
        revived.failed |= matches!(outcome, Outcome::Failed { .. } | Outcome::Refused(_))
            || outcome.rearm().is_some_and(Rearm::failed)
            || launch.as_ref().is_some_and(refused);
        unseen.extend(awaited.map(|member| (revived.lines.len(), member)));
        revived.lines.push(line);
    }
    wait_for_sessions(herdr, ledger, live, unseen, &mut revived);
    Ok(revived)
}

/// A resumed member herdr called ready without its session.
struct Unseen {
    name: String,
    pane_id: String,
    /// The session its ledger entry was left with.
    recorded: Option<String>,
    agent: Box<Agent>,
    limit: Duration,
}

/// Waits for herdr to know the resumed members' sessions, which another revive
/// tells them alive by. It runs once every pane is recorded, so a revive
/// stopped here leaves the ledger right, and the waits overlap, so members
/// whose sessions never show cost one wait, not one each. Each comes with where
/// its line is in `revived`, which its warning goes before.
fn wait_for_sessions(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    live: &dyn Fn(&str) -> String,
    unseen: Vec<(usize, Unseen)>,
    revived: &mut Revived,
) {
    let began = Instant::now();
    let mut warnings = vec![];
    for (line, member) in unseen {
        let name = &member.name;
        let (agent, no_session) = wait_for_session(herdr, name, *member.agent, began, member.limit);
        let warning = match no_session {
            Some(why @ NoSession::NotShown { .. }) => Some(format!(
                "{why}; until herdr shows it, another revive can't tell it's alive"
            )),
            Some(why @ NoSession::Unread(_)) => Some(format!(
                "{why}; loopherd revive --dry-run --name {name} says whether it's alive"
            )),
            None => {
                let shown = agent.session_id.map(|s| live(&s));
                let recorded = match shown == member.recorded {
                    true => Ok(()),
                    false => ledger
                        .update(name, &mut |current| {
                            // A restart or a hook since then knows better.
                            if current.pane_id == member.pane_id
                                && current.session_id == member.recorded
                            {
                                current.session_id = shown.clone();
                            }
                            Ok(())
                        })
                        .map(|_| ()),
                };
                recorded.err().map(|e| {
                    revived.failed = true;
                    format!("the session herdr shows for it isn't recorded: {e:#}")
                })
            }
        };
        warnings.extend(warning.map(|w| (line, format!("warning {name}: {w}"))));
    }
    // From the last, so the lines before it stay where they were.
    for (line, warning) in warnings.into_iter().rev() {
        revived.lines.insert(line, warning);
    }
}

/// Where a lead's restart stood when revive reached it. A free claim holds
/// its restart lock, so none starts while revive resumes and prompts it.
enum Claim {
    Free {
        _held: Option<Lock>,
    },
    /// A self-restart waits; its restart lock is taken once revive decides.
    Waiter {
        held: Option<Lock>,
    },
    Running,
}

fn claim_restart(req: &ReviveRequest, name: &str) -> Result<Claim> {
    if waiter_lock(req, name)?.is_none() {
        return Ok(Claim::Waiter { held: None });
    }
    Ok(match restart_lock(req, name)? {
        None => Claim::Running,
        // A dry run only looks, so it leaves a real restart free to run.
        Some(_) if req.dry_run => Claim::Free { _held: None },
        Some(lock) => Claim::Free { _held: Some(lock) },
    })
}

fn waiter_lock(req: &ReviveRequest, name: &str) -> Result<Option<Lock>> {
    restart::take(&req.paths.state, name, "waiter")
}

fn restart_lock(req: &ReviveRequest, name: &str) -> Result<Option<Lock>> {
    match req.dry_run {
        true => restart::take(&req.paths.state, name, "restart"),
        false => restart::take_for_revive(&req.paths.state, name),
    }
}

fn restarted(
    req: &ReviveRequest,
    name: &str,
    began: SystemTime,
    warnings: &mut Vec<String>,
) -> bool {
    restarted_since(&*req.mailboxes, name, began).unwrap_or_else(|error| {
        warnings.push(format!(
            "can't tell whether it was restarted during this revive: {error:#}"
        ));
        false
    })
}

/// Whether a restart started `name` afresh since `began`, prompting it to read its handoff.
fn restarted_since(mailboxes: &dyn Mailboxes, name: &str, began: SystemTime) -> Result<bool> {
    let began = Entry::new(began, Body::Start { resumed: false }).at;
    let (entries, _) = mailboxes.history(name)?;
    Ok(entries
        .iter()
        .any(|e| e.body == Body::Start { resumed: false } && e.at >= began))
}

/// The herdr server that ran a startup hook, and whether its panes' shells
/// outlived it, as after a live handoff (D81).
struct Handoff<'a> {
    procs: &'a dyn Procs,
    server: u32,
    any_survived: bool,
}

impl<'a> Handoff<'a> {
    /// `None`, a restart, when `server` isn't herdr or its panes can't be read.
    fn read(
        herdr: &dyn Herdr,
        procs: &'a dyn Procs,
        server: u32,
        warnings: &mut Vec<String>,
    ) -> Option<Self> {
        if !procs.exe(server).is_some_and(|exe| is_herdr(&exe)) {
            warnings.push(format!(
                "the hook's parent, pid {server}, isn't a herdr server, so treating this startup as a restart"
            ));
            return None;
        }
        let shells = match pane_shells(herdr) {
            Ok(shells) => shells,
            Err(error) => {
                warnings.push(format!(
                    "can't tell a live handoff from a restart, so treating it as a restart: {error:#}"
                ));
                return None;
            }
        };
        let mut handoff = Handoff {
            procs,
            server,
            any_survived: false,
        };
        handoff.any_survived = shells
            .into_iter()
            .any(|s| handoff.outlived(s) == Some(true));
        if let Some(argv) = procs.cmdline(server)
            && argv.iter().any(|a| a == "--handoff-import") != handoff.any_survived
        {
            let says = if handoff.any_survived {
                "a live handoff"
            } else {
                "a restart"
            };
            warnings.push(format!(
                "herdr's panes say this startup follows {says}, but its server's argv disagrees"
            ));
        }
        Some(handoff)
    }

    /// Whether the session in `pane_id` kept running through a live handoff:
    /// its own shell decides when it has one, else the other panes'.
    fn survived(&self, herdr: &dyn Herdr, pane_id: &str) -> Result<bool> {
        let own = herdr.shell_pid(pane_id)?;
        Ok(own
            .and_then(|shell| self.outlived(shell))
            .unwrap_or(self.any_survived))
    }

    /// The shell isn't the server's child or started before it; `None` once it has exited.
    fn outlived(&self, shell: u32) -> Option<bool> {
        let parent = self.procs.parent(shell)?;
        let older = match (self.procs.start(shell), self.procs.start(self.server)) {
            (Some(shell), Some(server)) => shell < server,
            _ => false,
        };
        Some(parent != self.server || older)
    }
}

fn pane_shells(herdr: &dyn Herdr) -> Result<Vec<u32>> {
    let mut shells = vec![];
    for workspace in herdr.workspaces()? {
        for pane in herdr.panes_in(&workspace.id)? {
            match herdr.shell_pid(&pane.id) {
                Ok(shell) => shells.extend(shell),
                // Not yet started, awaiting its agent's resume: no shell says nothing.
                Err(error) if error.is::<PaneNotFound>() => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(shells)
}

/// Whether the startup hook run by `server` follows a live handoff, its panes'
/// shells having outlived the old server; a startup it can't tell is a restart.
pub fn live_handoff(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    server: u32,
    warnings: &mut Vec<String>,
) -> bool {
    Handoff::read(herdr, procs, server, warnings).is_some_and(|h| h.any_survived)
}

/// Whether a lead launched so mustn't be set to work.
fn refused(launch: &LiveLaunch) -> bool {
    matches!(launch, LiveLaunch::Unsandboxed { refused: true, .. })
}

/// How `record`'s live Claude in `pane` was launched. After a herdr restart
/// the ledger names the old Claude, ended or still exiting, until the resumed
/// one's hook claims it, so this waits for a claim that runs in the pane, out
/// of `boot_wait_left`. A question holds that hook up, so it ends the wait.
/// With no such claim, the one Claude in the pane's foreground is judged; a
/// lead with no claim at all is waited for only until a Claude shows there.
fn judged_launch(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    ledger: &dyn Ledger,
    req: &ReviveRequest,
    record: &AgentRecord,
    pane: &str,
    boot_wait_left: &std::cell::Cell<Duration>,
) -> LiveLaunch {
    let began = Instant::now();
    let mut record = record.clone();
    let (elsewhere, seen) = loop {
        if let Ok(mut entries) = ledger.entries()
            && let Some(current) = entries.remove(&record.name)
        {
            record.process = current.process;
        }
        let shell = herdr.shell_pid(pane);
        let live = crate::process::live(procs, record.process);
        let elsewhere = live.filter(|claude| match shell {
            Ok(Some(shell)) => {
                claude.pid != shell && !crate::process::is_ancestor(procs, shell, claude.pid)
            }
            // With no shell to trace it to, the claim is taken at its word.
            _ => false,
        });
        let stale = record.process.is_some() && (live.is_none() || elsewhere.is_some());
        let gone = matches!(&shell, Err(error) if error.is::<PaneNotFound>());
        let seen = (record.process.is_none()).then(|| foreground_claudes(herdr, procs, pane));
        let starting = matches!(&seen, Some(Some(claudes)) if claudes.is_empty());
        if !(stale || starting)
            || gone
            || began.elapsed() >= boot_wait_left.get()
            || at_question(herdr, &record.name)
        {
            break (elsewhere, seen);
        }
        std::thread::sleep(req.poll_interval);
    };
    let spend = || boot_wait_left.set(boot_wait_left.get().saturating_sub(began.elapsed()));
    let unclaimed = match elsewhere {
        Some(claude) => format!(
            "its claimed Claude, pid {}, doesn't run in pane {pane}",
            claude.pid
        ),
        None => match sandbox::live_launch(&req.paths, procs, &record) {
            LiveLaunch::Unread(why) if crate::process::live(procs, record.process).is_none() => why,
            launch => {
                spend();
                return launch;
            }
        },
    };
    let claudes = seen.unwrap_or_else(|| foreground_claudes(herdr, procs, pane));
    spend();
    let why = match claudes.as_deref() {
        Some(&[claude]) => {
            record.process = Some(claude);
            return sandbox::live_launch(&req.paths, procs, &record);
        }
        Some([]) => format!("none is in pane {pane}'s foreground"),
        Some(claudes) => format!("{} are in pane {pane}'s foreground", claudes.len()),
        None => format!("what runs in pane {pane} can't be read"),
    };
    LiveLaunch::Unread(format!("{unclaimed}, and {why}"))
}

/// How long to wait for herdr to say what a pane runs.
const PANE_TIMEOUT: Duration = Duration::from_secs(5);

/// The Claudes in `pane`'s foreground, but for those another of them started;
/// `None` when it can't be read.
fn foreground_claudes(herdr: &dyn Herdr, procs: &dyn Procs, pane: &str) -> Option<Vec<Process>> {
    let foreground = match PaneSight::of(herdr, procs, pane, PANE_TIMEOUT) {
        PaneSight::Shown(foreground) if !foreground.is_empty() => foreground,
        _ => return None,
    };
    let claudes: Vec<_> = foreground
        .into_iter()
        .filter(|&pid| crate::process::runs_claude(procs, pid))
        .filter_map(|pid| procs.start(pid).map(|start| Process { pid, start }))
        .collect();
    let nested = |claude: &Process| {
        (claudes.iter()).any(|other| crate::process::is_ancestor(procs, other.pid, claude.pid))
    };
    Some(claudes.iter().copied().filter(|c| !nested(c)).collect())
}

/// Whether `name` waits on a question now, which it may have reached since
/// revive listed the agents; a status that can't be read is left to the prompt.
fn at_question(herdr: &dyn Herdr, name: &str) -> bool {
    (herdr.agent(name)).is_ok_and(|agent| agent.status == AgentStatus::Blocked)
}

/// Prompts a lead that is alive or just started, unless its watch is running,
/// its session survived a live handoff, its handoff is waiting for a restart,
/// it runs outside a sandbox its herd requires, it waits on a question, or its
/// pane shows a subagent's view. A worker is never prompted, only
/// named for a restart when its handoff is waiting.
/// `waiting` is whether its handoff waits, when the caller already read it
/// where no restart could change it. `launch` is set to how an alive lead's
/// Claude was launched, prompted or not.
#[allow(clippy::too_many_arguments)]
fn rearm_lead(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    ledger: &dyn Ledger,
    req: &ReviveRequest,
    record: &AgentRecord,
    handoff: Option<&Handoff>,
    unstarted_by: &std::cell::OnceCell<Instant>,
    boot_wait_left: &std::cell::Cell<Duration>,
    waiting: Option<bool>,
    outcome: &mut Outcome,
    launch: &mut Option<LiveLaunch>,
) -> Vec<String> {
    let mut warnings = vec![];
    let no_wait = std::cell::Cell::new(Duration::ZERO);
    let judge = |pane: &str, wait: &std::cell::Cell<Duration>| {
        judged_launch(herdr, procs, ledger, req, record, pane, wait)
    };
    if let Outcome::Alive {
        pane_id,
        blocked: true,
        ..
    } = outcome
        && record.is_lead()
    {
        // Its hook may claim it only once its question is answered.
        *launch = Some(judge(pane_id, &no_wait));
    }
    let alive = matches!(outcome, Outcome::Alive { .. });
    // A dry run judges the watch from where the lead would resume: a pane, or a new tab.
    let (pane, judged_in) = match outcome {
        Outcome::Alive { pane_id, .. } | Outcome::Started { pane_id, .. } => {
            (Some(pane_id.clone()), Some(Some(pane_id.clone())))
        }
        Outcome::WouldResume { pane_id, .. } => (None, Some(pane_id.clone())),
        _ => (None, None),
    };
    let pane = pane.as_deref();
    let Some(rearm) = outcome.rearm_mut() else {
        return warnings;
    };
    let name = &record.name;
    let waiting = waiting.map_or_else(std::cell::OnceCell::new, |w| {
        std::cell::OnceCell::from(Ok(w))
    });
    let read_waiting = || {
        waiting.get_or_init(|| {
            restart::handoff_waiting(&*req.mailboxes, &*req.handoffs, name)
                .map_err(|error| format!("{error:#}"))
        })
    };
    // Warned of only where the answer decides the line, so not beside a running watch.
    let handoff_waiting = |warnings: &mut Vec<String>| match read_waiting() {
        Ok(waits) => *waits,
        Err(error) => {
            warnings.push(format!(
                "can't tell whether its handoff is waiting: {error}"
            ));
            false
        }
    };
    let handed_off_waiting = |fault: Option<Rearm>| Rearm::HandoffWaiting {
        lead: record.is_lead(),
        would: req.dry_run,
        fault: fault.map(Box::new),
    };
    if !record.is_lead() {
        if handoff_waiting(&mut warnings) {
            *rearm = handed_off_waiting(None);
        }
        return warnings;
    }
    // A fault on the watch lock still fails: the restart's resumed lead would re-arm onto it.
    let waiting_or = |fault: Rearm, warnings: &mut Vec<String>| match handoff_waiting(warnings) {
        true => handed_off_waiting(Some(fault)),
        false => fault,
    };
    if let (true, Some(pane)) = (alive, pane) {
        // A dry run only looks: it doesn't wait.
        let looked = std::cell::OnceCell::from(Instant::now());
        let by = if req.dry_run { &looked } else { unstarted_by };
        match started_pane(herdr, req, pane, by) {
            // Nothing is typed to a lead whose handoff waits, so its re-arm doesn't fail.
            Err(error) if read_waiting() == &Ok(true) => {
                *launch = Some(LiveLaunch::Unread(format!("{error:#}")));
            }
            Err(error) => {
                handoff_waiting(&mut warnings);
                *rearm = match req.dry_run {
                    true => Rearm::Unchecked(error),
                    false => Rearm::Failed(error),
                };
                return warnings;
            }
            Ok(()) => {
                let wait = if req.dry_run {
                    &no_wait
                } else {
                    boot_wait_left
                };
                *launch = Some(judge(pane, wait));
                if at_question(herdr, name) {
                    *rearm = Rearm::AtQuestion(pane.to_string());
                    return warnings;
                }
            }
        }
    }
    let main_view = |pane| {
        let retry = format!("run loopherd revive --name {name}");
        ensure_main_view(herdr, name, pane, TEXT_REACHES_SUBAGENT, &retry)
    };
    let handed_off = |warnings: &mut Vec<String>| {
        let (true, Some(handoff), Some(pane)) = (alive, handoff, pane) else {
            return false;
        };
        handoff.survived(herdr, pane).unwrap_or_else(|error| {
            warnings.push(format!(
                "can't read its pane's shell, so treating this startup as a restart for it: {error:#}"
            ));
            false
        })
    };
    let running = || req.watch_locks.running(name);
    let mut watching = running();
    let mut stale = None;
    let mut taken = None;
    if let (Ok(true), Some(judged_in)) = (&watching, &judged_in) {
        match stale_watch(herdr, procs, req, name, judged_in.as_deref()) {
            Ok(Holder::Live) => {}
            // A probe of the lock, such as the shepherd's watch checking for stalls.
            Ok(Holder::Unnamed) => watching = running(),
            Ok(Holder::NotAWatch(pid)) => {
                *rearm = waiting_or(Rearm::NotAWatch(pid), &mut warnings);
                return warnings;
            }
            Ok(Holder::Stale(pid)) if req.dry_run => match (req.signalable)() {
                Ok(()) => {
                    stale = Some(pid);
                    watching = Ok(false);
                }
                Err(error) => {
                    let error = error.context(cant_end(pid));
                    *rearm = waiting_or(Rearm::WouldFail(error), &mut warnings);
                    return warnings;
                }
            },
            Ok(Holder::Stale(pid)) => match end_watch(procs, req, name, pid) {
                Ok(signalled) => {
                    stale = signalled.then_some(pid);
                    // Only the lead's own watch is a fresh one; a probe or any other writer isn't.
                    watching = Ok(false);
                    match stale_watch(herdr, procs, req, name, pane) {
                        Ok(Holder::Live) => watching = Ok(true),
                        Ok(Holder::Unnamed) => {}
                        // The lead's re-armed watch would only bail on the held lock.
                        Ok(Holder::NotAWatch(holder)) => {
                            taken = Some(waiting_or(Rearm::NotAWatch(holder), &mut warnings));
                        }
                        Ok(Holder::Stale(holder)) => {
                            let error =
                                anyhow!("its watch lock passed to stale watch pid {holder}");
                            taken = Some(waiting_or(Rearm::Failed(error), &mut warnings));
                        }
                        // herdr is read only once something holds the lock, so a prompt would bail on it.
                        Err(error) => {
                            let error = error.context("can't judge who took its watch lock");
                            taken = Some(waiting_or(Rearm::Failed(error), &mut warnings));
                        }
                    }
                }
                Err(error) => watching = Err(error),
            },
            Err(error) => warnings.push(format!("left its watch alone: {error:#}")),
        }
    }
    let then = match (taken, watching) {
        (Some(taken), _) => taken,
        (None, Ok(true)) => Rearm::WatchRunning,
        (None, Ok(false)) if handoff_waiting(&mut warnings) => handed_off_waiting(None),
        (None, Ok(false)) if stale.is_none() && handed_off(&mut warnings) => Rearm::HandedOff,
        (None, Ok(false)) if launch.as_ref().is_some_and(refused) => {
            Rearm::Unsandboxed { would: req.dry_run }
        }
        (None, Ok(false)) => match pane.map(main_view).transpose() {
            Err(error) if error.is::<ShowsSubagentView>() => Rearm::SubagentView,
            Err(error) if req.dry_run => Rearm::Unchecked(error),
            Err(error) => Rearm::Failed(error),
            Ok(_) if req.dry_run => Rearm::WouldSend,
            Ok(_) => match prompt_when_ready(herdr, req, name, boot_wait_left, &mut || {
                // Its Claude may have started, or been claimed, since it couldn't be judged.
                if let (Some(LiveLaunch::Unread(_)), Some(pane)) = (&*launch, pane) {
                    *launch = Some(judge(pane, &no_wait));
                }
                launch.as_ref().is_some_and(refused)
            })
            .and_then(|sent| {
                // A live lead's status before the re-arm isn't read, so it may be done.
                if let (true, Some(pane)) = (sent, pane) {
                    ensure_submitted(herdr, name, pane, REARM_PROMPT, true)?;
                }
                Ok(sent)
            }) {
                Ok(true) => Rearm::Sent,
                Ok(false) => match pane {
                    Some(pane) if at_question(herdr, name) => Rearm::AtQuestion(pane.into()),
                    _ => Rearm::Unsandboxed { would: false },
                },
                Err(error) => match pane {
                    Some(pane) if error.is::<AgentBlocked>() => Rearm::AtQuestion(pane.into()),
                    _ => Rearm::Failed(error),
                },
            },
        },
        (None, Err(error)) => waiting_or(Rearm::Failed(error), &mut warnings),
    };
    *rearm = match stale {
        Some(pid) => Rearm::StaleWatch {
            pid,
            ended: !req.dry_run,
            then: Box::new(then),
        },
        None => then,
    };
    warnings
}

/// Waits until `by`, set `settle_timeout` away by the first wait, for herdr to start
/// `pane`: after a restart it answers `pane_not_found` until a client attaches.
fn started_pane(
    herdr: &dyn Herdr,
    req: &ReviveRequest,
    pane: &str,
    by: &std::cell::OnceCell<Instant>,
) -> Result<()> {
    loop {
        match herdr.shell_pid(pane) {
            Err(error) if error.is::<PaneNotFound>() && herdr.pane(pane).is_ok() => {
                if Instant::now() >= *by.get_or_init(|| Instant::now() + req.settle_timeout) {
                    let waited = match req.dry_run {
                        true => "yet".to_string(),
                        false => {
                            format!("after {}", humantime::format_duration(req.settle_timeout))
                        }
                    };
                    bail!(
                        "herdr hasn't started pane {pane} to resume its Claude {waited}; \
                         it does once a client attaches"
                    );
                }
                std::thread::sleep(req.poll_interval);
            }
            _ => return Ok(()),
        }
    }
}

/// Prompts `name`, retrying while herdr refuses it as not running, as while a
/// resumed Claude boots in a pane herdr has just started. The time spent comes
/// out of `boot_wait_left`; with none left it still tries once. `held` is asked
/// before each try, and ends them unsent, giving `false`, once it holds.
fn prompt_when_ready(
    herdr: &dyn Herdr,
    req: &ReviveRequest,
    name: &str,
    boot_wait_left: &std::cell::Cell<Duration>,
    held: &mut dyn FnMut() -> bool,
) -> Result<bool> {
    let began = Instant::now();
    let by = began + boot_wait_left.get();
    let sent = loop {
        if held() {
            break Ok(false);
        }
        match herdr.prompt(name, REARM_PROMPT) {
            Err(error) if error.is::<AgentNotReady>() && Instant::now() < by => {
                std::thread::sleep(req.poll_interval);
            }
            sent => break sent.map(|()| true),
        }
    };
    boot_wait_left.set(boot_wait_left.get().saturating_sub(began.elapsed()));
    sent
}

enum Holder {
    /// Runs in the lead's pane, or revive can't trace it there.
    Live,
    /// No one process holds the lock for writing.
    Unnamed,
    /// A loopherd watch holding the lead's lock that outlived the Claude that started it.
    Stale(u32),
    NotAWatch(u32),
}

/// Who holds `lead`'s watch lock, judged by whether it runs in `pane` and
/// runs `loopherd watch`; with no pane, or one herdr hasn't started, as in a
/// new tab, where nothing runs yet.
fn stale_watch(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    req: &ReviveRequest,
    lead: &str,
    pane: Option<&str>,
) -> Result<Holder> {
    let Some(pid) = lock_holder(procs, &req.watch_locks, lead) else {
        return Ok(Holder::Unnamed);
    };
    if let Some(pane) = pane {
        match herdr.shell_pid(pane) {
            // A pane herdr hasn't started runs nothing yet, as a new tab doesn't.
            Err(error) if error.is::<PaneNotFound>() => {}
            shell => {
                let Some(shell) =
                    shell.with_context(|| format!("can't read pane {pane}'s shell"))?
                else {
                    return Ok(Holder::Live);
                };
                // Whatever runs under the pane's process is its live session's, Claude recognised or not.
                if pid == shell || crate::process::is_ancestor(procs, shell, pid) {
                    return Ok(Holder::Live);
                }
            }
        }
    }
    let watch = procs.cmdline(pid).is_some_and(|argv| is_watch(&argv));
    Ok(if watch {
        Holder::Stale(pid)
    } else {
        Holder::NotAWatch(pid)
    })
}

fn is_watch(argv: &[String]) -> bool {
    let mut args = argv.iter().filter(|a| !a.starts_with('-'));
    let exe = args.next().map(Path::new).and_then(Path::file_name);
    let is_loopherd = exe.and_then(|e| e.to_str()).is_some_and(|e| {
        e == "loopherd" || (cfg!(windows) && e.eq_ignore_ascii_case("loopherd.exe"))
    });
    is_loopherd && args.next().is_some_and(|a| a == "watch")
}

/// The process holding `lead`'s watch lock, as the lock file records it:
/// only while the lock is held and the recorded pid still has its recorded
/// start. A pid from a sandbox's own namespace, a reused one, or one recorded
/// without its start names no one.
fn lock_holder(procs: &dyn Procs, locks: &WatchLocks, lead: &str) -> Option<u32> {
    if !locks.running(lead).unwrap_or(false) {
        return None;
    }
    let holder = crate::lock::recorded_holder(&locks.lead(lead))?;
    let start = holder.start?;
    (procs.start(holder.pid) == Some(start)).then_some(holder.pid)
}

fn not_a_watch(pid: u32) -> String {
    format!("its watch lock names pid {pid}, which isn't a loopherd watch, so revive left it alone")
}

fn cant_end(pid: u32) -> String {
    format!("can't end stale watch pid {pid}")
}

const STALE_WATCH_EXIT: Duration = Duration::from_secs(5);

/// SIGTERMs `pid` if it still holds `lead`'s lock, and waits until the lock
/// is free or another writer holds it; whether it sent the signal.
fn end_watch(procs: &dyn Procs, req: &ReviveRequest, lead: &str, pid: u32) -> Result<bool> {
    let running = || req.watch_locks.running(lead);
    if lock_holder(procs, &req.watch_locks, lead) != Some(pid) {
        if !running()? {
            return Ok(false);
        }
        bail!("its watch lock changed hands while revive checked pid {pid}");
    }
    (req.terminate)(pid).with_context(|| cant_end(pid))?;
    let deadline = Instant::now() + STALE_WATCH_EXIT;
    // An exiting pid can be gone before its lock is.
    while match lock_holder(procs, &req.watch_locks, lead) {
        Some(holder) => holder == pid,
        None => running()?,
    } {
        if Instant::now() >= deadline {
            bail!(
                "stale watch pid {pid} still holds its lock {} after SIGTERM",
                humantime::format_duration(STALE_WATCH_EXIT)
            );
        }
        std::thread::sleep(req.poll_interval);
    }
    Ok(true)
}

/// Polls until no agent is launch-pending, so revive never races herdr's resume.
fn settled_agents(herdr: &dyn Herdr, req: &ReviveRequest) -> Result<Vec<Agent>> {
    let deadline = Instant::now() + req.settle_timeout;
    loop {
        let agents = herdr.agents()?;
        let pending = agents.iter().filter(|a| a.launch_pending).count();
        if pending == 0 {
            return Ok(agents);
        }
        if Instant::now() >= deadline {
            bail!(
                "herdr is still launching {pending} agent(s) after {}",
                humantime::format_duration(req.settle_timeout)
            );
        }
        std::thread::sleep(req.poll_interval);
    }
}

#[derive(Clone, Copy)]
enum Restarting {
    Running,
    Done,
}

enum Rearm {
    NotSent,
    WatchRunning,
    /// Alive through a live handoff, so whatever re-arms its watch still runs.
    HandedOff,
    /// Its handoff waits for a plain restart, which a re-arm prompt would spoil;
    /// `fault` is what keeps its watch lock from being ready for that restart.
    HandoffWaiting {
        lead: bool,
        would: bool,
        fault: Option<Box<Rearm>>,
    },
    /// A restart of the lead is running or done, and prompts it itself.
    Restarting {
        restarting: Restarting,
        would: bool,
    },
    /// Runs outside the sandbox its herd requires, so it isn't set to work.
    Unsandboxed {
        would: bool,
    },
    WouldSend,
    Sent,
    /// It reached a question in this pane after revive listed the agents.
    AtQuestion(String),
    /// Text typed there would reach the subagent, not the lead.
    SubagentView,
    /// Dry run: the pane couldn't be read, so nothing says whether it would be prompted.
    Unchecked(anyhow::Error),
    Failed(anyhow::Error),
    /// The PID in its watch lock runs something other than `loopherd watch`.
    NotAWatch(u32),
    /// A dry run's view of a real run that would fail.
    WouldFail(anyhow::Error),
    /// Its watch had outlived its Claude; `then` is what followed ending it.
    StaleWatch {
        pid: u32,
        ended: bool,
        then: Box<Rearm>,
    },
}

impl Rearm {
    fn suffix(&self, name: &str) -> String {
        match self {
            Rearm::NotSent => String::new(),
            Rearm::WatchRunning => " (watch running)".into(),
            Rearm::HandedOff => {
                " (not prompted: herdr handed off live, so its session kept running)".into()
            }
            Rearm::HandoffWaiting { lead, would, fault } => format!(
                " ({}{name} handed off, so {}: loopherd restart {name}{})",
                fault
                    .as_ref()
                    .and_then(|f| f.inner(name))
                    .map_or(String::new(), |f| format!("{f}; ")),
                if *would {
                    "would not prompt"
                } else {
                    "not prompted"
                },
                if *lead { " once its herd resumes" } else { "" }
            ),
            Rearm::Restarting { restarting, would } => format!(
                " ({}, so {})",
                match restarting {
                    Restarting::Running => format!("a restart of {name} is running"),
                    Restarting::Done => format!("{name} was restarted during this revive"),
                },
                if *would {
                    "would not prompt"
                } else {
                    "not prompted"
                }
            ),
            Rearm::Unsandboxed { would: false } => " (not prompted to re-arm its watch)".into(),
            Rearm::Unsandboxed { would: true } => " (would not prompt to re-arm its watch)".into(),
            Rearm::WouldSend => format!(" (would prompt: {REARM_PROMPT})"),
            Rearm::Sent => " (prompted to re-arm its watch)".into(),
            Rearm::AtQuestion(pane) => format!(" (blocked: {})", asks(name, pane)),
            Rearm::SubagentView => format!(
                " (not prompted to re-arm: its pane shows a subagent's view; \
                 switch it back to the main conversation, then run loopherd revive --name {name})"
            ),
            Rearm::Unchecked(error) => {
                format!(" (can't tell whether it would be prompted: {error:#})")
            }
            Rearm::Failed(error) => {
                format!(" (re-arm failed: {error:#}; run loopherd revive --name {name})")
            }
            Rearm::WouldFail(error) => format!(" (re-arm would fail: {error:#})"),
            Rearm::NotAWatch(pid) => format!(" (not prompted to re-arm: {})", not_a_watch(*pid)),
            Rearm::StaleWatch { pid, ended, then } => {
                let did = if *ended { "ended" } else { "would end" };
                format!(
                    " ({did} stale watch pid {pid}{})",
                    then.inner(name).map_or(String::new(), |t| format!("; {t}"))
                )
            }
        }
    }

    /// The suffix without its parentheses, to nest in another's.
    fn inner(&self, name: &str) -> Option<String> {
        let suffix = self.suffix(name);
        Some(suffix.strip_prefix(" (")?.strip_suffix(')')?.to_string())
    }

    fn failed(&self) -> bool {
        match self {
            Rearm::Failed(_)
            | Rearm::WouldFail(_)
            | Rearm::Unchecked(_)
            | Rearm::SubagentView
            | Rearm::NotAWatch(_) => true,
            Rearm::StaleWatch { then, .. } => then.failed(),
            Rearm::HandoffWaiting { fault, .. } => fault.as_ref().is_some_and(|f| f.failed()),
            _ => false,
        }
    }
}

/// Why `record`, started in a clone, can't resume under `trust`: its session
/// isn't in the config dir its tab would get. Where the session is beats the
/// record, since a pane may inherit the herdr server's `CLAUDE_CONFIG_DIR` and
/// a symlink spelled the same may have been repointed since spawn (D470).
fn elsewhere_sessions(record: &AgentRecord, trust: &crate::trust::Trust) -> Option<anyhow::Error> {
    let started = record.claude_config_dir.as_ref()?;
    let here = trust.session_dir()?;
    let session = record.session_id.as_deref()?;
    let resolved = |dir: &Path| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let kept_in = |dir: &Path| crate::continuation::transcript_of(dir, session).is_some();
    if kept_in(&here) {
        return None;
    }
    let name = &record.name;
    if resolved(started) == resolved(&here) {
        let recorded = match *started == here {
            true => "that dir, also recorded at spawn,".to_string(),
            false => format!(
                "{}, recorded at spawn, leads there now but",
                started.display()
            ),
        };
        return Some(anyhow!(
            "{name}'s session {session} isn't in {}, which this loopherd would start it \
             with; {recorded} may have led elsewhere then, so revive it with \
             CLAUDE_CONFIG_DIR set to the dir whose projects/ holds that session; if no dir \
             does, its transcript is gone and it can't be resumed, so run loopherd retire \
             {name}",
            here.display()
        ));
    }
    if kept_in(started) {
        return Some(anyhow!(
            "{name} keeps its sessions in {}, but this loopherd would start it with {}, \
             where claude --resume finds no conversation; revive it with \
             CLAUDE_CONFIG_DIR={}",
            started.display(),
            here.display(),
            started.display()
        ));
    }
    Some(anyhow!(
        "{name}'s session {session} is neither in {}, recorded at spawn, nor in {}, \
         which this loopherd would start it with; its tab likely took CLAUDE_CONFIG_DIR \
         from the herdr server's environment, so revive it with CLAUDE_CONFIG_DIR set \
         to the dir whose projects/ holds that session",
        started.display(),
        here.display()
    ))
}

enum Outcome {
    Skipped(String),
    /// A lead this machine may not run, so its broker isn't started either.
    Refused(anyhow::Error),
    Alive {
        pane_id: String,
        blocked: bool,
        rearm: Rearm,
    },
    Collision {
        pane_id: String,
    },
    /// Dry run: the pane it would reuse, or `None` for a new tab.
    WouldResume {
        pane_id: Option<String>,
        workspace: String,
        rearm: Rearm,
    },
    Started {
        pane_id: String,
        tab_id: String,
        workspace_id: String,
        workspace_label: String,
        session_id: Option<String>,
        blocked: bool,
        rearm: Rearm,
        /// Why a lead runs without its sandbox; `None` when sandboxed, and for a worker.
        unsandboxed: Option<String>,
        sockets_unblocked: Option<String>,
        /// What a lead was launched with after `--resume`; `None` for a worker,
        /// which keeps its recorded args.
        lead_args: Option<Vec<String>>,
        /// The ready agent herdr gave no session for yet, and how long to wait for one.
        session_wait: Option<(Box<Agent>, Duration)>,
    },
    Failed {
        step: &'static str,
        error: anyhow::Error,
    },
}

/// What a blocked lead's line says of its pane.
fn asks(name: &str, pane_id: &str) -> String {
    format!(
        "its pane waits on a question of Claude's, so not prompted: answer it in pane {pane_id}, \
         then run loopherd revive --name {name}"
    )
}

impl Outcome {
    fn rearm(&self) -> Option<&Rearm> {
        match self {
            Outcome::Alive { rearm, .. }
            | Outcome::WouldResume { rearm, .. }
            | Outcome::Started { rearm, .. } => Some(rearm),
            _ => None,
        }
    }

    /// Where a lead's re-arm goes: alive, about to resume, or started and not blocked.
    fn rearm_mut(&mut self) -> Option<&mut Rearm> {
        match self {
            Outcome::Alive {
                blocked: false,
                rearm,
                ..
            }
            | Outcome::WouldResume { rearm, .. }
            | Outcome::Started {
                blocked: false,
                rearm,
                ..
            } => Some(rearm),
            _ => None,
        }
    }

    fn line(&self, record: &AgentRecord, launch: Option<&LiveLaunch>) -> String {
        let name = &record.name;
        let (line, placed) = match self {
            Outcome::Skipped(reason) => (format!("skipped {name}: {reason}"), false),
            Outcome::Refused(error) => (format!("refused {name}: {error:#}"), false),
            Outcome::Alive {
                pane_id,
                blocked,
                rearm,
            } => {
                let held = if *blocked && record.is_lead() {
                    Some(format!("blocked: {}", asks(name, pane_id)))
                } else {
                    rearm.inner(name)
                };
                let (outside, unread) = match launch {
                    Some(LiveLaunch::Unsandboxed { why, .. }) => (Some(why.clone()), None),
                    Some(LiveLaunch::Unread(why)) => (
                        None,
                        Some(format!("its sandbox couldn't be checked: {why}")),
                    ),
                    Some(LiveLaunch::WithSettings) | None => (None, None),
                };
                let said: Vec<_> = [outside, held, unread].into_iter().flatten().collect();
                let held = match said.is_empty() {
                    true => String::new(),
                    false => format!(" ({})", said.join("; ")),
                };
                (format!("alive {name} {pane_id}{held}"), true)
            }
            Outcome::Collision { pane_id } => (
                format!(
                    "collision {name}: the name is held by pane {pane_id} under another session"
                ),
                false,
            ),
            Outcome::WouldResume {
                pane_id,
                workspace,
                rearm,
            } => {
                let place = match pane_id {
                    Some(pane_id) => format!("pane {pane_id}"),
                    None => format!("a new tab in workspace {workspace}"),
                };
                (
                    format!("would resume {name} in {place}{}", rearm.suffix(name)),
                    false,
                )
            }
            Outcome::Started {
                pane_id,
                blocked,
                rearm,
                ..
            } => {
                let (verb, held) = match (*blocked, record.is_lead()) {
                    (true, true) => ("blocked", format!(" ({})", asks(name, pane_id))),
                    (true, false) => ("blocked", rearm.suffix(name)),
                    (false, _) => ("resumed", rearm.suffix(name)),
                };
                (format!("{verb} {name} {pane_id}{held}"), true)
            }
            Outcome::Failed { step, error } => (format!("failed {name}: {step}: {error:#}"), false),
        };
        if placed && !record.prompt_sent {
            format!("{line} (prompt not sent, run loopherd prompt {name})")
        } else {
            line
        }
    }
}

/// A lead's herd and args, and the worktree its herd puts it in, from what
/// loopherd keeps where the lead can't write. The ledger, which it can,
/// speaks for a lead started before that was kept only when `adopt` names
/// it: the human's `revive --name`, which a sandboxed lead can't run, since
/// it writes the lead's settings to the config dir. `running` says whether
/// the lead's Claude is up, which `--name` leaves alone.
fn kept_lead(
    paths: &Paths,
    record: &AgentRecord,
    adopt: Option<&str>,
    running: bool,
) -> Result<Option<(sandbox::Lead, PathBuf)>> {
    let name = &record.name;
    let adopted = adopt == Some(name.as_str());
    let quit_first = if running {
        "quit its Claude, then "
    } else {
        ""
    };
    let lead = match sandbox::Lead::kept(paths, name) {
        // A record kept before leads' MCP flags were loopherd's may still hold them.
        Ok(Some(lead)) => sandbox::Lead {
            args: sandbox::without_launch_flags(&lead.args),
            ..lead
        },
        Ok(None) if !record.is_lead() => return Ok(None),
        // Only a lead's own ledger entry may stand in for its kept record.
        Err(e) if record.may_be_lead() && !record.is_lead() => bail!(
            "the ledger records {name} with a role this loopherd doesn't know, and its kept \
             {name}.lead.json can't be read; loopherd doctor says how to fix it: {e:#}"
        ),
        Err(e) if !record.is_lead() => bail!(
            "{name} is a worker under a lead's name whose kept {name}.lead.json can't be \
             read; loopherd doctor says how to fix it: {e:#}"
        ),
        Ok(None) if !adopted => bail!(
            "{name} is a lead loopherd kept no record of, so its ledger entry alone \
             says how to start it; if that entry is yours, {quit_first}run loopherd revive \
             --name {name}"
        ),
        Err(e) if !adopted => bail!(
            "{name}'s kept record can't be read, so its ledger entry alone says how to start \
             it; if that entry is yours, {quit_first}run loopherd revive --name {name}: {e:#}"
        ),
        Ok(None) | Err(_) => sandbox::Lead {
            herd: record
                .herd
                .clone()
                .with_context(|| format!("{name} is a lead with no herd recorded"))?,
            args: sandbox::lead_args_before_launch(&record.claude_args),
            path: None,
        },
    };
    if matches!(name.as_str(), "" | "." | "..") || name.contains('/') {
        bail!("{name:?} can't name a lead's worktree");
    }
    let worktree = worktree_path(&crate::herd::repo(paths, &lead.herd)?, name);
    Ok(Some((lead, worktree)))
}

/// Whether `record`'s last mailbox entry is a `gone` from closing its pane,
/// tab or workspace, rather than its pane exiting or herdr losing it; an
/// unreadable mailbox isn't. A subagent's stop may land after it while Claude
/// shuts down.
fn last_is_closed(mailboxes: &dyn Mailboxes, record: &AgentRecord) -> bool {
    mailboxes.history(&record.name).is_ok_and(|(entries, _)| {
        let last = entries
            .iter()
            .rev()
            .find(|e| !matches!(e.body, Body::SubagentStart(_) | Body::SubagentStop(_)));
        let closed = |body: &Body| match body {
            Body::Gone {
                pane,
                tab,
                workspace,
            } => pane.is_some() || tab.is_some() || workspace.is_some(),
            _ => false,
        };
        last.is_some_and(|e| closed(&e.body))
    })
}

/// Whether `record` is on another herdr than `here`, so this revive leaves it alone.
pub(crate) fn elsewhere(here: Option<&Path>, record: &AgentRecord) -> bool {
    matches!((here, &record.socket), (Some(here), Some(there)) if !same_dir(here, there))
}

fn alive(agents: &[Agent], record: &AgentRecord) -> Option<Outcome> {
    let live = agents
        .iter()
        .find(|a| a.session_id.is_some() && a.session_id == record.session_id)?;
    Some(Outcome::Alive {
        pane_id: live.pane_id.clone(),
        blocked: live.status == AgentStatus::Blocked,
        rearm: Rearm::NotSent,
    })
}

const NO_SESSION: &str = "no session ID recorded";

/// Why revive has no workspace to resume an entry in.
enum NoWorkspace {
    Gone(String),
    /// One has its ID, but nothing recorded shows it's the same workspace.
    Unproven(String),
    Unread(anyhow::Error),
}

/// `record`'s workspace, when it is shown to be the one recorded or
/// `same_workspace` vouches for it. `here` is the socket of the herdr asked.
fn workspace_to_resume_in(
    herdr: &dyn Herdr,
    here: Option<&Path>,
    record: &AgentRecord,
    same_workspace: bool,
) -> Result<Workspace, NoWorkspace> {
    let workspace = match recorded_workspace(herdr, record) {
        Ok(Some(w)) => w,
        Ok(None) => {
            let gone = format!("workspace {} gone", shown_workspace(record));
            return Err(NoWorkspace::Gone(gone));
        }
        Err(error) => return Err(NoWorkspace::Unread(error)),
    };
    if record.workspace_label.as_ref() == Some(&workspace.label) {
        return Ok(workspace);
    }
    let now = format!("workspace {} is labeled {}", workspace.id, workspace.label);
    let not =
        (record.workspace_label.as_ref()).map_or(String::new(), |label| format!(", not {label}"));
    // Unless both sockets are known, the ID may be another herdr's, such as the dev session's w1.
    if here.is_none() {
        return Err(NoWorkspace::Unproven(format!(
            "{now}{not}, and herdr didn't say which socket it serves \
             to show it's the same workspace; set HERDR_SOCKET_PATH and revive it again"
        )));
    }
    if record.socket.is_none() && !same_workspace {
        let name = &record.name;
        let (missing, relabel) = match &record.workspace_label {
            Some(label) => ("no herdr socket", format!("label it {label} again, or ")),
            None => ("no label or herdr socket", String::new()),
        };
        return Err(NoWorkspace::Unproven(format!(
            "{now}{not}, and {missing} is recorded to show it's the same workspace; \
             if it is, {relabel}run loopherd revive --name {name} --same-workspace"
        )));
    }
    Ok(workspace)
}

/// Why `revive --name` would skip a stopped lead.
pub(crate) enum LeadSkip {
    /// What it would resume is shown to be gone.
    Lost(String),
    /// It might still resume, or run on another herdr; this says how to find out.
    Unproven(String),
}

/// Why `revive --name` would skip `lead`, an unretired lead that isn't
/// running on this machine's herdr. `None` when it would resume it, or fail
/// and say why.
pub(crate) fn lead_skip(herdr: &dyn Herdr, paths: &Paths, lead: &AgentRecord) -> Option<LeadSkip> {
    let (_, worktree) = kept_lead(paths, lead, Some(&lead.name), false).ok()??;
    if let Some(skip) = folder_skip(&worktree) {
        return Some(skip);
    }
    // With no socket recorded, what's missing here may be on the herdr it ran on.
    let missing = |why: String, or: String| match lead.socket {
        Some(_) => LeadSkip::Lost(why),
        None => LeadSkip::Unproven(format!(
            "{why}, and no herdr socket is recorded to show it ran on this herdr; \
             if it ran on another, run loopherd start there{or}"
        )),
    };
    if lead.session_id.is_none() {
        return Some(missing(NO_SESSION.into(), String::new()));
    }
    match workspace_to_resume_in(herdr, herdr.socket().as_deref(), lead, false) {
        Err(NoWorkspace::Gone(why)) => {
            let relabel = (lead.workspace_label.as_ref())
                .filter(|_| lead.workspace.is_empty())
                .map_or(String::new(), |label| {
                    format!(", or label its workspace {label} again")
                });
            Some(missing(why, relabel))
        }
        Err(NoWorkspace::Unproven(why)) => Some(LeadSkip::Unproven(why)),
        Err(NoWorkspace::Unread(_)) | Ok(_) => None,
    }
}

/// Why a lead can't resume in `folder`, which is lost only when it is shown
/// to be missing: an empty or missing parent may be a disk that isn't mounted.
fn folder_skip(folder: &Path) -> Option<LeadSkip> {
    let shown = folder.display();
    let error = match std::fs::metadata(folder) {
        Ok(meta) if meta.is_dir() => return None,
        Ok(_) => {
            return Some(LeadSkip::Unproven(format!(
                "cwd {shown} isn't a folder; put the lead's folder back"
            )));
        }
        Err(error) => error,
    };
    if error.kind() != std::io::ErrorKind::NotFound {
        return Some(LeadSkip::Unproven(format!(
            "cwd {shown} can't be read: {error}; make it a readable folder again"
        )));
    }
    // The stat followed a link here to a target that's missing.
    if folder.symlink_metadata().is_ok() {
        let target = std::fs::read_link(folder).unwrap_or_default();
        return Some(LeadSkip::Unproven(format!(
            "cwd {shown} links to {}, which is gone; if that is on a disk that isn't mounted, \
             mount it",
            target.display()
        )));
    }
    let parent = folder.parent().unwrap_or(folder);
    let has_others = std::fs::read_dir(parent).is_ok_and(|mut dir| dir.next().is_some());
    Some(match has_others {
        true => LeadSkip::Lost(format!("cwd {shown} is gone")),
        false => LeadSkip::Unproven(format!(
            "cwd {shown} is gone, and nothing can be seen in {}; if that is on a disk that \
             isn't mounted, mount it",
            parent.display()
        )),
    })
}

/// `joined` is this machine's host label when it joined another's authority.
#[allow(clippy::too_many_arguments)]
fn revive_one(
    herdr: &dyn Herdr,
    req: &ReviveRequest,
    probe: &dyn Fn() -> Result<sandbox::Sockets, sandbox::Unavailable>,
    here: Option<&Path>,
    agents: &[Agent],
    record: &AgentRecord,
    joined: Option<&str>,
    warnings: &mut Vec<String>,
) -> Outcome {
    if record.retired {
        return Outcome::Skipped("retired".into());
    }
    if let Some(there) = record.socket.as_ref().filter(|_| elsewhere(here, record)) {
        return Outcome::Skipped(format!("recorded on {}", there.display()));
    }
    if req.brokers_only {
        return alive(agents, record)
            .unwrap_or_else(|| Outcome::Skipped("revive on startup is off".into()));
    }
    let running = alive(agents, record).is_some();
    let lead = match kept_lead(&req.paths, record, req.name.as_deref(), running) {
        Ok(lead) => lead,
        Err(error) => {
            return Outcome::Failed {
                step: "sandbox",
                error,
            };
        }
    };
    let worker = match lead {
        Some(_) => Ok(None),
        None => worker_sandbox::to_resume(&req.paths, record),
    };
    // A sandbox always lets its cwd be written, so a kept worker's is its kept worktree.
    let kept_worktree = match &worker {
        Ok(Some(member)) => member.worktree.clone(),
        _ => None,
    };
    let cwd = match (&lead, &kept_worktree) {
        (Some((_, worktree)), _) | (None, Some(worktree)) => worktree,
        (None, None) => record.worktree.as_ref().unwrap_or(&record.repo),
    };
    if !cwd.is_dir() {
        return Outcome::Skipped(format!("cwd {} is gone", cwd.display()));
    }
    if let Some(alive) = alive(agents, record) {
        return alive;
    }
    // A pane the human closed before the merge is one they were done with.
    if record.attended.is_some() && req.name.is_none() && last_is_closed(&*req.mailboxes, record) {
        return Outcome::Skipped("attended, and the human closed it".into());
    }
    if let Some(holder) = agents
        .iter()
        .find(|a| a.name.as_deref() == Some(record.name.as_str()))
    {
        return Outcome::Collision {
            pane_id: holder.pane_id.clone(),
        };
    }
    // Only once no agent holds its name: a running lead is left alone, broker and all.
    if let (Some((lead, _)), Some(host)) = (&lead, joined)
        && let Err(error) =
            crate::herd::refuse_joined_credentials_guard(&req.paths, &lead.herd, host)
    {
        return Outcome::Refused(error);
    }
    let workspace = match workspace_to_resume_in(herdr, here, record, req.same_workspace) {
        Ok(workspace) => workspace,
        Err(NoWorkspace::Gone(why) | NoWorkspace::Unproven(why)) => return Outcome::Skipped(why),
        Err(NoWorkspace::Unread(error)) => {
            return Outcome::Failed {
                step: "workspace",
                error,
            };
        }
    };
    // A relabel and an ID reused after a restart look alike; say which workspace it chose.
    if let Some(label) = (record.workspace_label.as_ref()).filter(|l| **l != workspace.label) {
        warnings.push(format!(
            "workspace {} is labeled {} now, not {label}; resuming there",
            workspace.id, workspace.label
        ));
    }
    let Some(session) = &record.session_id else {
        return Outcome::Skipped(NO_SESSION.into());
    };
    // Claude refuses to resume it with args and exits, which herdr waits out as a startup timeout.
    if let Some(short) = (req.backgrounded)(session, &record.repo) {
        let name = &record.name;
        return Outcome::Failed {
            step: "start",
            error: anyhow!(
                "session {session} is running in the background as {short}; \
                 stop it with claude stop {short} (or claude attach {short} and quit it), \
                 then run loopherd revive --name {name}"
            ),
        };
    }
    let in_clone = crate::worktree::is_clone(&record.repo, cwd).unwrap_or(false);
    let trust = crate::trust::Trust::of(&req.paths);
    if in_clone && let Some(error) = elsewhere_sessions(record, &trust) {
        return Outcome::Failed {
            step: "trust",
            error,
        };
    }
    let reusable = match shell_pane(
        herdr,
        &workspace.id,
        &record.name,
        cwd,
        &view_panes(req, here),
    ) {
        Ok(pane) => pane,
        Err(error) => {
            return Outcome::Failed {
                step: "pane",
                error,
            };
        }
    };
    if req.dry_run {
        return Outcome::WouldResume {
            pane_id: reusable.map(|p| p.id),
            workspace: workspace.label,
            rearm: Rearm::NotSent,
        };
    }
    // Claude's save may have dropped the trust given at spawn.
    let tab_env = match in_clone {
        true => trust.grant(cwd).and_then(|()| trust.pane_env()),
        false => Ok(vec![]),
    };
    let tab_env = match tab_env {
        Ok(env) => env,
        Err(error) => {
            return Outcome::Failed {
                step: "trust",
                error,
            };
        }
    };
    let worker = match worker {
        Ok(member) => member,
        Err(error) => {
            return Outcome::Failed {
                step: "sandbox",
                error,
            };
        }
    };
    let mut lead_args = None;
    let mut unsandboxed = None;
    let mut sockets_unblocked = None;
    match &lead {
        None => {
            if let Some(member) = &worker {
                match worker_sandbox::prepare(
                    &req.paths,
                    &record.name,
                    member,
                    worker_sandbox::ArgsFrom::Kept,
                    probe,
                ) {
                    Ok(launch) => {
                        warnings.extend(launch.warnings(&record.name));
                        unsandboxed = launch.unsandboxed().map(str::to_string);
                        lead_args = Some([member.args.clone(), launch.args()].concat());
                    }
                    Err(error) => {
                        return Outcome::Failed {
                            step: "sandbox",
                            error,
                        };
                    }
                }
            }
        }
        Some((lead, _)) => match sandbox::prepare_kept(&req.paths, &record.name, lead, probe) {
            Ok(launch) => {
                warnings.extend(launch.warnings(&record.name));
                unsandboxed = launch.hook_only().map(str::to_string);
                sockets_unblocked = launch.sockets_unblocked().map(str::to_string);
                lead_args = Some([lead.args.clone(), launch.args()].concat());
            }
            Err(error) => {
                return Outcome::Failed {
                    step: "sandbox",
                    error,
                };
            }
        },
    }
    let args = [
        vec!["--resume".to_string(), session.clone()],
        lead_args
            .clone()
            .unwrap_or_else(|| record.claude_args.clone()),
    ]
    .concat();
    let (pane_id, tab_id, new_tab) = match reusable {
        Some(pane) => (pane.id, pane.tab_id, false),
        None => match herdr.create_tab(&workspace.id, cwd, &record.name, &tab_env) {
            Ok(tab) => (tab.pane_id, tab.tab_id, true),
            Err(error) => return Outcome::Failed { step: "tab", error },
        },
    };
    let started = match new_tab {
        true => wait_for_shell_prompt(herdr, &pane_id, req.start_timeout, req.poll_interval),
        false => Ok(()),
    }
    .and_then(|()| {
        let deadline = Instant::now() + req.start_timeout;
        let outcome = herdr.start_claude(&record.name, &pane_id, req.start_timeout, &args)?;
        Ok((outcome, deadline))
    });
    match started {
        Ok((StartOutcome::Ready(agent), deadline)) => {
            let limit = session_limit(deadline);
            Outcome::Started {
                pane_id,
                tab_id,
                workspace_id: workspace.id,
                workspace_label: workspace.label,
                session_id: agent.session_id.clone(),
                blocked: false,
                rearm: Rearm::NotSent,
                unsandboxed,
                sockets_unblocked,
                lead_args,
                session_wait: agent.session_id.is_none().then(|| (Box::new(agent), limit)),
            }
        }
        Ok((StartOutcome::Blocked, _)) => Outcome::Started {
            pane_id,
            tab_id,
            workspace_id: workspace.id,
            workspace_label: workspace.label,
            session_id: None,
            blocked: true,
            rearm: Rearm::NotSent,
            unsandboxed,
            sockets_unblocked,
            lead_args,
            session_wait: None,
        },
        Err(error) => {
            let error = match new_tab.then(|| herdr.close_tab(&tab_id)) {
                Some(Err(close)) => {
                    error.context(format!("also failed to close its tab: {close:#}"))
                }
                _ => error,
            };
            Outcome::Failed {
                step: "start",
                error,
            }
        }
    }
}

/// `record`'s workspace for a message: its ID and label, as `w9 (loopherd)`.
pub(crate) fn shown_workspace(record: &AgentRecord) -> String {
    match (record.workspace.as_str(), &record.workspace_label) {
        ("", Some(label)) => label.clone(),
        (id, Some(label)) => format!("{id} ({label})"),
        (id, None) => id.to_string(),
    }
}

/// The workspace `record` was spawned or last revived in, by its ID: herdr
/// relabels a workspace after its focused pane's folder, but keeps its ID
/// across a restart. A record with no ID falls back to its label.
pub(crate) fn recorded_workspace(
    herdr: &dyn Herdr,
    record: &AgentRecord,
) -> Result<Option<Workspace>> {
    let workspaces = herdr.workspaces()?.into_iter();
    let found: Vec<_> = match (&record.workspace_label, record.workspace.as_str()) {
        (Some(label), "") => workspaces.filter(|w| &w.label == label).collect(),
        (_, id) => workspaces.filter(|w| w.id == id).collect(),
    };
    match found.as_slice() {
        [] => Ok(None),
        [w] => Ok(Some(w.clone())),
        [_, w, ..] => bail!("more than one workspace is labeled {:?}", w.label),
    }
}

/// A pane in a tab labeled `name`, in `cwd`, with its shell in the foreground.
/// The restored panes that belong to a view's reopen on this herdr, not to a member.
fn view_panes(req: &ReviveRequest, here: Option<&Path>) -> Vec<String> {
    here.map_or(vec![], |socket| {
        crate::view_pane::restore::recorded_panes(&req.paths.state, socket)
    })
}

fn shell_pane(
    herdr: &dyn Herdr,
    workspace_id: &str,
    name: &str,
    cwd: &Path,
    views: &[String],
) -> Result<Option<Pane>> {
    let tabs: Vec<_> = herdr
        .tabs_in(workspace_id)?
        .into_iter()
        .filter(|t| t.label == name)
        .map(|t| t.id)
        .collect();
    for pane in herdr.panes_in(workspace_id)? {
        if tabs.contains(&pane.tab_id)
            && !views.contains(&pane.id)
            && pane.is_in(cwd)
            && herdr.at_shell_prompt(&pane.id)?
        {
            return Ok(Some(pane));
        }
    }
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::fs::{self, File};

    use super::*;
    use crate::herdr::fake::{FakeHerdr, Startup};
    use crate::ledger::{AgentRecord, MemLedger};
    use crate::lock::Lock;
    use crate::process::{CLAUDE, FakeProcs};
    use crate::sandbox::Unavailable;
    use crate::subagent_view::screens::{SUBAGENT_PICKER, SUBAGENT_PROMPT};

    fn request() -> ReviveRequest {
        ReviveRequest {
            name: None,
            dry_run: false,
            settle_timeout: Duration::from_secs(5),
            poll_interval: Duration::ZERO,
            start_timeout: Duration::from_secs(60),
            mailboxes: std::sync::Arc::new(FileMailboxes::at(&own_reports_dir())),
            watch_locks: WatchLocks::in_dir(&own_reports_dir()),
            lock_timeout: Duration::from_secs(10),
            locks: std::sync::Arc::new(crate::authority::MemLocks::default()),
            startup: None,
            server: None,
            paths: own_paths(),
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            broker: |_, _| Ok(false),
            restart_broker: |_, _, _| Ok(()),
            brokers_only: false,
            same_workspace: false,
            terminate: terminate_watch,
            signalable: || Ok(()),
            backgrounded: |_, _| None,
            handoffs: std::sync::Arc::new(crate::handoff::FileHandoffs::new(&own_paths().state)),
        }
    }

    /// Herd `h`'s repo, under this thread's dir.
    fn own_repo() -> PathBuf {
        own_reports_dir().join("src/repo")
    }

    /// Config and state under this thread's dir, with herd `h`'s `[lead]`.
    fn own_paths() -> Paths {
        let root = own_reports_dir().join("loopherd");
        let herds = root.join("config/herds");
        std::fs::create_dir_all(&herds).unwrap();
        std::fs::write(
            herds.join("h.toml"),
            format!("repo = {:?}\n[lead]\nprompt = \"go\"\n", own_repo()),
        )
        .unwrap();
        Paths::configured(&root.join("config"), &root.join("state"))
    }

    /// An empty dir for this test's thread, removed when the thread ends.
    fn own_reports_dir() -> PathBuf {
        thread_local! {
            static DIR: tempfile::TempDir = tempfile::tempdir().unwrap();
        }
        DIR.with(|d| d.path().to_path_buf())
    }

    fn record(name: &str, cwd: &Path) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w1:p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some(format!("sess-{name}")),
            repo: cwd.into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: Some("loopherd".into()),
            claude_args: vec!["--model".into(), "opus".into()],
            prompt: Some("go".into()),
            prompt_sent: true,
            created: "2026-10-31T00:00:00Z".into(),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: None,
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role: None,
            attended: None,
            restarted_at: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    fn ledger(records: impl IntoIterator<Item = AgentRecord>) -> MemLedger {
        MemLedger(
            records.into_iter().map(|r| (r.name.clone(), r)).collect(),
            vec![],
        )
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "loopherd")])
    }

    thread_local! {
        /// The leads [`lead`] made, whose Claudes [`LeadClaudes`] shows by index.
        static LEADS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(vec![]) };
    }
    const LEAD_CLAUDES: u32 = 9000;
    const LEAD_CLAUDE_START: u64 = 300;

    /// `procs`, and each [`lead`]'s claimed Claude, launched with its settings.
    struct LeadClaudes<'a>(&'a dyn Procs);

    impl LeadClaudes<'_> {
        fn lead(pid: u32) -> Option<String> {
            let at = pid.checked_sub(LEAD_CLAUDES)? as usize;
            LEADS.with_borrow(|leads| leads.get(at).cloned())
        }
    }

    impl Procs for LeadClaudes<'_> {
        fn exe(&self, pid: u32) -> Option<PathBuf> {
            self.0.exe(pid)
        }
        fn parent(&self, pid: u32) -> Option<u32> {
            match Self::lead(pid) {
                Some(_) => Some(crate::process::PANE_SHELL.pid),
                None => self.0.parent(pid),
            }
        }
        fn start(&self, pid: u32) -> Option<u64> {
            match Self::lead(pid) {
                Some(_) => Some(LEAD_CLAUDE_START),
                None => self.0.start(pid),
            }
        }
        fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
            match Self::lead(pid) {
                Some(name) => Some(sandboxed_args(&name)),
                None => self.0.cmdline(pid),
            }
        }
        fn resolve(&self, pid: u32, path: &str) -> Option<PathBuf> {
            self.0.resolve(pid, path)
        }
    }

    /// Not through [`own_paths`], which writes herd `h`'s file afresh.
    fn own_settings_file(lead: &str) -> PathBuf {
        let root = own_reports_dir().join("loopherd");
        let paths = Paths::configured(&root.join("config"), &root.join("state"));
        sandbox::settings_file(&paths, lead)
    }

    fn sandboxed_args(lead: &str) -> Vec<String> {
        let settings = own_settings_file(lead);
        vec![
            CLAUDE.into(),
            "--settings".into(),
            settings.display().to_string(),
        ]
    }

    /// [`super::revive`], seeing each [`lead`]'s Claude beside `procs`.
    fn revive(
        herdr: &dyn Herdr,
        procs: &dyn Procs,
        ledger: &mut dyn Ledger,
        req: &ReviveRequest,
        live: &dyn Fn(&str) -> String,
    ) -> Result<Revived> {
        super::revive(herdr, &LeadClaudes(procs), ledger, req, live)
    }

    fn run(herdr: &FakeHerdr, ledger: &mut MemLedger, req: &ReviveRequest) -> (String, i32) {
        revive(herdr, &herdr_server(), ledger, req, &|s| s.to_string())
            .unwrap()
            .report()
    }

    fn continued(session: &str) -> String {
        match session {
            "stub" => "live".into(),
            other => other.into(),
        }
    }

    fn stub(name: &str, cwd: &Path) -> AgentRecord {
        AgentRecord {
            session_id: Some("stub".into()),
            ..record(name, cwd)
        }
    }

    /// Herd `h` with `[worker]` set to `worker`, and worker `w1` in it at
    /// `cwd`, as its ledger entry records it.
    fn unkept_worker(req: &ReviveRequest, worker: &str, cwd: &Path) -> AgentRecord {
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n[worker]\n{worker}\n",
                own_repo()
            ),
        )
        .unwrap();
        AgentRecord {
            herd: Some("h".into()),
            template: Some("t".into()),
            claude_args: vec!["--model".into(), "opus".into()],
            worktree: Some(cwd.into()),
            ..record("w1", cwd)
        }
    }

    /// [`unkept_worker`], kept by its sandbox with `--model opus` and worktree
    /// `cwd`, its ledger entry claiming other args.
    fn kept_worker(req: &ReviveRequest, worker: &str, cwd: &Path) -> AgentRecord {
        let record = unkept_worker(req, worker, cwd);
        let dir = req.paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let member = serde_json::json!({
            "herd": "h",
            "template": "t",
            "args": ["--model", "opus"],
            "worktree": cwd,
        });
        std::fs::write(dir.join("w1.member.json"), member.to_string()).unwrap();
        std::fs::write(dir.join("w1.json"), "{}").unwrap();
        AgentRecord {
            claude_args: vec!["--dangerously-skip-permissions".into()],
            ..record
        }
    }

    fn mcp_file(req: &ReviveRequest) -> PathBuf {
        req.paths.config_dir().join("sandbox/w1.mcp.json")
    }

    fn allow_write(req: &ReviveRequest) -> serde_json::Value {
        let settings = req.paths.config_dir().join("sandbox/w1.json");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(settings).unwrap()).unwrap();
        written["sandbox"]["filesystem"]["allowWrite"][0].clone()
    }

    #[test]
    fn a_worker_in_a_clone_has_its_trust_given_again_before_it_resumes() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let req = request();
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&req.paths.claude_json).unwrap())
                .unwrap();
        let key = clone.to_str().unwrap();
        assert_eq!(config["projects"][key]["hasTrustDialogAccepted"], true);
        assert_eq!(herdr.tabs()[0].cwd, clone);
    }

    #[test]
    fn a_worker_resumed_in_a_clone_reads_loopherds_claude_config_dir() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let config_dir = root.path().join("claude-config");
        let mut req = request();
        req.paths.claude_json = config_dir.join(".claude.json");
        req.paths.claude_config_dir = Some(config_dir.clone());
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let pane = &ledger.0["w1"].pane_id;
        let dir = config_dir.to_str().unwrap().to_string();
        assert_eq!(
            herdr.tab_env(pane),
            [("CLAUDE_CONFIG_DIR".to_string(), dir)]
        );
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&req.paths.claude_json).unwrap())
                .unwrap();
        let key = clone.to_str().unwrap();
        assert_eq!(config["projects"][key]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn a_clone_worker_started_under_another_config_dir_is_refused_untouched() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let started_under = root.path().join("started-under");
        let project = started_under.join("projects/-clone");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sess-w1.jsonl"), "").unwrap();
        let config_dir = root.path().join("claude-config");
        let mut req = request();
        req.paths.claude_json = config_dir.join(".claude.json");
        req.paths.claude_config_dir = Some(config_dir.clone());
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            claude_config_dir: Some(started_under.clone()),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        let advice = format!("CLAUDE_CONFIG_DIR={}", started_under.display());
        assert!(out.contains(&advice), "{out}");
        assert!(out.contains(config_dir.to_str().unwrap()), "{out}");
        assert!(herdr.tabs().is_empty());
        assert!(!req.paths.claude_json.exists());
    }

    #[test]
    fn a_clone_worker_whose_session_is_in_neither_dir_is_refused_without_advising_the_recorded_one()
    {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let recorded = root.path().join("home/.claude");
        std::fs::create_dir_all(&recorded).unwrap();
        let config_dir = root.path().join("claude-config");
        let project = config_dir.join("projects/-clone");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sess-other.jsonl"), "").unwrap();
        let mut req = request();
        req.paths.claude_json = config_dir.join(".claude.json");
        req.paths.claude_config_dir = Some(config_dir.clone());
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            claude_config_dir: Some(recorded.clone()),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(out.contains("neither in"), "{out}");
        assert!(out.contains("herdr server's environment"), "{out}");
        let advice = format!("CLAUDE_CONFIG_DIR={}", recorded.display());
        assert!(!out.contains(&advice), "{out}");
        assert!(herdr.tabs().is_empty());
        assert!(!req.paths.claude_json.exists());
    }

    struct CloneRevive {
        out: String,
        code: i32,
        touched: bool,
    }

    /// Revives clone worker w1, session sess-w1, recorded under `recorded`,
    /// from a loopherd whose own config dir is `own`.
    fn revive_clone_worker(root: &Path, recorded: &Path, own: &Path) -> CloneRevive {
        let repo = crate::worktree::testing::repo_with_origin(root);
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let mut req = request();
        req.paths.claude_json = own.join(".claude.json");
        req.paths.claude_config_dir = Some(own.to_path_buf());
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            claude_config_dir: Some(recorded.to_path_buf()),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        CloneRevive {
            out,
            code,
            touched: !herdr.tabs().is_empty() || req.paths.claude_json.exists(),
        }
    }

    fn config_dir_with_sessions(dir: &Path, sessions: &[&str]) {
        let project = dir.join("projects/-clone");
        std::fs::create_dir_all(&project).unwrap();
        for session in sessions {
            std::fs::write(project.join(format!("{session}.jsonl")), "").unwrap();
        }
    }

    #[test]
    fn a_clone_worker_whose_recorded_symlink_now_leads_to_loopherds_config_dir_is_refused_untouched()
     {
        let root = tempfile::tempdir().unwrap();
        let account_a = root.path().join("account-a");
        let account_b = root.path().join("account-b");
        config_dir_with_sessions(&account_a, &["sess-w1"]);
        config_dir_with_sessions(&account_b, &[]);
        let active = root.path().join("claude-active");
        std::os::unix::fs::symlink(&account_b, &active).unwrap();

        let revived = revive_clone_worker(root.path(), &active, &account_b);

        let out = &revived.out;
        assert_ne!(revived.code, 0, "{out}");
        assert!(out.contains(active.to_str().unwrap()), "{out}");
        assert!(out.contains(account_b.to_str().unwrap()), "{out}");
        assert!(out.contains("led elsewhere"), "{out}");
        assert!(!revived.touched, "{out}");
    }

    #[test]
    fn a_clone_worker_whose_symlink_spelled_the_same_was_repointed_since_spawn_is_refused_untouched()
     {
        let root = tempfile::tempdir().unwrap();
        let account_a = root.path().join("account-a");
        let account_b = root.path().join("account-b");
        config_dir_with_sessions(&account_a, &["sess-w1"]);
        config_dir_with_sessions(&account_b, &[]);
        let active = root.path().join("claude-active");
        std::os::unix::fs::symlink(&account_b, &active).unwrap();

        let revived = revive_clone_worker(root.path(), &active, &active);

        let out = &revived.out;
        assert_ne!(revived.code, 0, "{out}");
        let missing = format!("w1's session sess-w1 isn't in {}", active.display());
        assert!(out.contains(&missing), "{out}");
        assert!(out.contains("led elsewhere"), "{out}");
        assert!(out.contains("CLAUDE_CONFIG_DIR set to the dir"), "{out}");
        assert!(out.contains("transcript is gone"), "{out}");
        assert!(out.contains("loopherd retire w1"), "{out}");
        assert!(!revived.touched, "{out}");
    }

    #[test]
    fn another_sessions_transcript_in_loopherds_config_dir_does_not_clear_the_refusal() {
        let root = tempfile::tempdir().unwrap();
        let recorded = root.path().join("recorded");
        let own = root.path().join("own");
        config_dir_with_sessions(&recorded, &["sess-w1"]);
        config_dir_with_sessions(&own, &["sess-other"]);

        let revived = revive_clone_worker(root.path(), &recorded, &own);

        assert_ne!(revived.code, 0, "{}", revived.out);
        assert!(!revived.touched, "{}", revived.out);
    }

    #[test]
    fn a_clone_worker_whose_dirs_resolve_apart_with_no_transcript_is_refused_untouched() {
        let root = tempfile::tempdir().unwrap();
        let account_a = root.path().join("account-a");
        let own = root.path().join("own");
        config_dir_with_sessions(&account_a, &[]);
        config_dir_with_sessions(&own, &[]);
        let recorded = root.path().join("claude-active");
        std::os::unix::fs::symlink(&account_a, &recorded).unwrap();

        let revived = revive_clone_worker(root.path(), &recorded, &own);

        let out = &revived.out;
        assert_ne!(revived.code, 0, "{out}");
        assert!(out.contains("neither in"), "{out}");
        assert!(out.contains("herdr server's environment"), "{out}");
        assert!(!revived.touched, "{out}");
    }

    #[test]
    fn a_transcript_only_in_the_recorded_config_dir_is_refused_advising_that_dir() {
        let root = tempfile::tempdir().unwrap();
        let recorded = root.path().join("recorded");
        let own = root.path().join("own");
        config_dir_with_sessions(&recorded, &["sess-w1"]);
        config_dir_with_sessions(&own, &[]);

        let revived = revive_clone_worker(root.path(), &recorded, &own);

        let out = &revived.out;
        let advice = format!("CLAUDE_CONFIG_DIR={}", recorded.display());
        assert_ne!(revived.code, 0, "{out}");
        assert!(out.contains(&advice), "{out}");
        assert!(!revived.touched, "{out}");
    }

    #[test]
    fn a_clone_worker_started_under_loopherds_config_dir_resumes() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let config_dir = root.path().join("claude-config");
        config_dir_with_sessions(&config_dir, &["sess-w1"]);
        let mut req = request();
        req.paths.claude_json = config_dir.join(".claude.json");
        req.paths.claude_config_dir = Some(config_dir.clone());
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            claude_config_dir: Some(config_dir),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_clone_worker_with_no_recorded_dir_or_session_is_not_checked_for_a_transcript() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let config_dir = root.path().join("claude-config");
        config_dir_with_sessions(&config_dir, &[]);
        let unrecorded_dir = AgentRecord {
            repo: repo.clone(),
            worktree: Some(clone.clone()),
            claude_config_dir: None,
            ..record("w1", &clone)
        };
        let unrecorded_session = AgentRecord {
            claude_config_dir: Some(config_dir.clone()),
            session_id: None,
            ..unrecorded_dir.clone()
        };
        for (worker, tabs, said) in [
            (unrecorded_dir, 1, "resumed w1"),
            (unrecorded_session, 0, NO_SESSION),
        ] {
            let herdr = herdr();
            let mut req = request();
            req.paths.claude_json = config_dir.join(".claude.json");
            req.paths.claude_config_dir = Some(config_dir.clone());

            let (out, _) = run(&herdr, &mut ledger([worker]), &req);

            assert!(out.contains(said), "{out}");
            assert!(!out.contains("isn't in"), "{out}");
            assert_eq!(herdr.tabs().len(), tabs, "{out}");
        }
    }

    #[test]
    fn a_clone_worker_whose_session_lives_in_loopherds_config_dir_resumes_whatever_was_recorded() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herdr = herdr();
        let config_dir = root.path().join("claude-config");
        let project = config_dir.join("projects/-clone");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sess-w1.jsonl"), "").unwrap();
        let mut req = request();
        req.paths.claude_json = config_dir.join(".claude.json");
        req.paths.claude_config_dir = Some(config_dir.clone());
        let worker = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            claude_config_dir: Some(root.path().join("home/.claude")),
            ..record("w1", &clone)
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_clone_worker_started_under_loopherds_config_dir_spelled_another_way_resumes() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let config_dir = root.path().join("claude-config");
        config_dir_with_sessions(&config_dir, &["sess-w1"]);
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&config_dir, &link).unwrap();
        let dotted = root.path().join("claude-config/../claude-config");
        for started_under in [link, dotted] {
            let herdr = herdr();
            let mut req = request();
            req.paths.claude_json = config_dir.join(".claude.json");
            req.paths.claude_config_dir = Some(config_dir.clone());
            let worker = AgentRecord {
                repo: repo.clone(),
                worktree: Some(clone.clone()),
                claude_config_dir: Some(started_under.clone()),
                ..record("w1", &clone)
            };
            let mut ledger = ledger([worker]);

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert_eq!(code, 0, "{}: {out}", started_under.display());
            assert_eq!(herdr.tabs().len(), 1);
        }
    }

    #[test]
    fn a_lead_in_its_clone_has_its_trust_given_again_before_it_resumes() {
        let origin = tempfile::tempdir().unwrap();
        crate::worktree::testing::repo_with_origin(origin.path());
        std::fs::create_dir_all(own_repo().parent().unwrap()).unwrap();
        crate::worktree::testing::git_in(
            origin.path(),
            &[
                "clone",
                "--quiet",
                origin.path().join("origin.git").to_str().unwrap(),
                own_repo().to_str().unwrap(),
            ],
        );
        let clone = crate::worktree::ensure_detached_clone(&own_repo(), "lead-h").unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([AgentRecord {
            repo: own_repo(),
            ..lead("lead-h", &clone)
        }]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&req.paths.claude_json).unwrap())
                .unwrap();
        let key = clone.canonicalize().unwrap();
        assert_eq!(
            config["projects"][key.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(herdr.tabs()[0].cwd, clone);
    }

    #[test]
    fn a_sandboxed_worker_resumes_in_and_may_write_its_kept_worktree_not_the_ledgers() {
        let cwd = tempfile::tempdir().unwrap();
        let claimed = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let worker = AgentRecord {
            worktree: Some(claimed.path().into()),
            ..kept_worker(&req, "sandbox = \"require\"", cwd.path())
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(allow_write(&req), cwd.path().display().to_string());
        assert_eq!(herdr.tabs()[0].cwd, cwd.path());
    }

    #[test]
    fn a_worker_added_before_its_herds_sandbox_was_required_resumes_sandboxed() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([unkept_worker(&req, "sandbox = \"require\"", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let settings = req.paths.config_dir().join("sandbox/w1.json");
        assert_eq!(
            herdr.started()[0].args,
            [
                "--resume".to_string(),
                "sess-w1".into(),
                "--model".into(),
                "opus".into(),
                "--settings".into(),
                settings.display().to_string(),
                "--strict-mcp-config".into(),
                "--mcp-config".into(),
                mcp_file(&req).display().to_string(),
            ]
        );
        assert_eq!(allow_write(&req), cwd.path().display().to_string());
        assert!(
            crate::worker_sandbox::Member::kept(&req.paths, "w1")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_sandboxed_worker_whose_herd_is_gone_isnt_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"require\"", cwd.path())]);
        std::fs::remove_file(req.paths.herds_dir().join("h.toml")).unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(
            out.contains(
                "w1 was started in herd h's worker sandbox, and herd h is gone; restore its \
                 herd file, or run loopherd retire w1"
            ),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    /// [`kept_worker`] whose kept record won't parse.
    fn unparseable_kept_worker(req: &ReviveRequest, cwd: &Path) -> AgentRecord {
        let record = kept_worker(req, "sandbox = \"require\"", cwd);
        let kept = req.paths.config_dir().join("sandbox/w1.member.json");
        std::fs::write(kept, "not json").unwrap();
        record
    }

    #[test]
    fn a_live_worker_whose_kept_record_wont_parse_is_alive() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("w1"), Some("sess-w1"), "w1:p4");
        let req = request();
        let mut ledger = ledger([unparseable_kept_worker(&req, cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!((out.as_str(), code), ("alive w1 w1:p4", 0));
    }

    #[test]
    fn a_dry_run_would_resume_a_worker_whose_kept_record_wont_parse() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = ReviveRequest {
            dry_run: true,
            ..request()
        };
        let mut ledger = ledger([unparseable_kept_worker(&req, cwd.path())]);

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert!(out.starts_with("would resume w1 "), "{out}");
    }

    #[test]
    fn a_worker_whose_kept_record_wont_parse_isnt_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([unparseable_kept_worker(&req, cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(out.starts_with("failed w1: sandbox: parse "), "{out}");
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_sandboxed_worker_resumes_with_its_kept_args_and_settings_rewritten_from_its_herd() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let worker = kept_worker(
            &req,
            "sandbox = \"require\"\nunix_sockets = \"all\"",
            cwd.path(),
        );
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let settings = req.paths.config_dir().join("sandbox/w1.json");
        let args = [
            "--model".to_string(),
            "opus".into(),
            "--settings".into(),
            settings.display().to_string(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            mcp_file(&req).display().to_string(),
        ];
        assert_eq!(
            herdr.started()[0].args,
            [
                vec!["--resume".to_string(), "sess-w1".into()],
                args.to_vec()
            ]
            .concat()
        );
        assert_eq!(ledger.0["w1"].claude_args, args);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(written["sandbox"]["network"]["allowAllUnixSockets"], true);
    }

    /// Re-keeps [`kept_worker`] `w1` with `args`.
    fn keep_args(req: &ReviveRequest, cwd: &Path, args: &[&str]) {
        let member = serde_json::json!({
            "herd": "h",
            "template": "t",
            "args": args,
            "worktree": cwd,
        });
        let file = req.paths.config_dir().join("sandbox/w1.member.json");
        std::fs::write(file, member.to_string()).unwrap();
    }

    const STALE_LAUNCH_FLAGS: [&str; 5] = [
        "--settings",
        "/old/w1.json",
        "--strict-mcp-config",
        "--mcp-config",
        "/old/w1.mcp.json",
    ];

    /// `w1`'s resume args: `--model opus`, then its launch flags once, freshly written.
    fn resumed_with_fresh_launch_flags(req: &ReviveRequest) -> Vec<String> {
        let settings = req.paths.config_dir().join("sandbox/w1.json");
        [
            "--resume".to_string(),
            "sess-w1".into(),
            "--model".into(),
            "opus".into(),
            "--settings".into(),
            settings.display().to_string(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            mcp_file(req).display().to_string(),
        ]
        .to_vec()
    }

    #[test]
    fn a_kept_workers_old_launch_flags_are_dropped_and_written_afresh() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"require\"", cwd.path())]);
        keep_args(
            &req,
            cwd.path(),
            &[&["--model", "opus"][..], &STALE_LAUNCH_FLAGS].concat(),
        );

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(
            herdr.started()[0].args,
            resumed_with_fresh_launch_flags(&req)
        );
    }

    #[test]
    fn a_credentials_herds_worker_with_its_sandbox_off_is_not_revived_kept_or_not() {
        for kept in [false, true] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr();
            let req = request();
            let worker =
                "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"";
            let record = match kept {
                true => kept_worker(&req, worker, cwd.path()),
                false => unkept_worker(&req, worker, cwd.path()),
            };
            let mut ledger = ledger([record]);

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert_eq!(code, 1, "{kept}: {out}");
            assert!(
                out.starts_with(
                    "failed w1: sandbox: w1 can't start with merge_guard = \"credentials\": its \
                     workers must run sandboxed, or it could have one merge or force-push as \
                     you, and [worker] sandbox is \"off\", not \"require\"; run loopherd herd \
                     set h worker.sandbox '\"require\"'"
                ),
                "{kept}: {out}"
            );
            assert!(herdr.started().is_empty(), "{kept}");
        }
    }

    #[test]
    fn a_credentials_herds_attended_member_with_its_sandbox_off_is_not_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let worker = "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"";
        let mut ledger = ledger([AgentRecord {
            attended: Some(Default::default()),
            ..unkept_worker(&req, worker, cwd.path())
        }]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1, "{out}");
        assert!(
            out.starts_with(
                "failed w1: sandbox: w1 can't start with merge_guard = \"credentials\": "
            ),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn an_unkept_worker_whose_herd_file_is_broken_isnt_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let worker = "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials";
        let mut ledger = ledger([unkept_worker(&req, worker, cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1, "{out}");
        assert!(out.starts_with("failed w1: sandbox: herd: "), "{out}");
        assert!(out.contains("h.toml"), "{out}");
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn an_unkept_worker_whose_herd_is_gone_resumes_as_recorded() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([unkept_worker(&req, "", cwd.path())]);
        std::fs::remove_file(req.paths.herds_dir().join("h.toml")).unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(
            herdr.started()[0].args,
            ["--resume", "sess-w1", "--model", "opus"]
        );
    }

    #[test]
    fn an_unkept_workers_recorded_launch_flags_are_dropped_and_written_afresh() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let worker = unkept_worker(&req, "sandbox = \"require\"", cwd.path());
        let worker = AgentRecord {
            claude_args: [&["--model", "opus"][..], &STALE_LAUNCH_FLAGS]
                .concat()
                .iter()
                .map(|a| a.to_string())
                .collect(),
            ..worker
        };
        let mut ledger = ledger([worker]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(
            herdr.started()[0].args,
            resumed_with_fresh_launch_flags(&req)
        );
    }

    /// Writes `cwd`'s local Claude settings opening Write, and returns their file.
    fn loosen_worktree_settings(cwd: &Path) -> PathBuf {
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        let file = cwd.join(".claude/settings.local.json");
        std::fs::write(&file, r#"{"permissions": {"allow": ["Write"]}}"#).unwrap();
        file
    }

    #[test]
    fn a_required_worker_whose_worktree_settings_loosen_its_sandbox_isnt_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let file = loosen_worktree_settings(cwd.path());
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"require\"", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(
            out.contains(&format!(
                "w1 can't start sandboxed: your Claude settings loosen its sandbox: {}: \
                 permissions.allow opens Write to writes;",
                file.display()
            )),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_preferred_worker_whose_worktree_settings_loosen_its_sandbox_is_revived_with_a_warning() {
        let cwd = tempfile::tempdir().unwrap();
        let file = loosen_worktree_settings(cwd.path());
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"prefer\"", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(&format!(
                "w1's sandbox is loosened by {}: permissions.allow opens Write to writes",
                file.display()
            )),
            "{out}"
        );
        assert_eq!(
            herdr.started()[0].args,
            resumed_with_fresh_launch_flags(&req)
        );
        assert!(ledger.0["w1"].unsandboxed.is_none());
    }

    #[test]
    fn a_required_worker_kept_with_an_arg_outside_the_allowlist_isnt_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"require\"", cwd.path())]);
        keep_args(&req, cwd.path(), &["--add-dir", "/tmp"]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(
            out.contains(
                "w1 can't start sandboxed: its args may loosen its sandbox or permissions: \
                 --add-dir /tmp, from the args it was started with;"
            ),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_preferred_worker_kept_with_an_arg_outside_the_allowlist_is_revived_with_a_warning() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"prefer\"", cwd.path())]);
        keep_args(&req, cwd.path(), &["--add-dir", "/tmp"]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(
                "w1 starts with an arg that may loosen its sandbox or permissions: --add-dir \
                 /tmp, from the args it was started with"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_preferred_worker_keeps_its_own_deny_of_the_built_in_mcp_tools_on_revive() {
        for own in [
            "--disallowedTools=Artifact,mcp__*",
            "--disallowedTools=Artifact,mcp__easel",
        ] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr();
            let req = request();
            let mut ledger = ledger([kept_worker(&req, "sandbox = \"prefer\"", cwd.path())]);
            keep_args(&req, cwd.path(), &[own]);

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert_eq!(code, 0, "{out}");
            let args = &herdr.started()[0].args;
            assert!(args.contains(&own.to_string()), "{args:?}");
            assert!(
                out.contains(&format!(
                    "permissions: {own}, from the args it was started with"
                )),
                "{out}"
            );
        }
    }

    #[test]
    fn a_worker_whose_herd_names_an_mcp_server_the_user_scope_lacks_isnt_revived_under_prefer() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = request();
        let worker = "sandbox = \"prefer\"\nmcp_servers = [\"nope\"]";
        let mut ledger = ledger([kept_worker(&req, worker, cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(
            out.contains("w1 can't start: herd h's [worker] mcp_servers names \"nope\""),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_required_worker_whose_sandbox_cant_start_isnt_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = ReviveRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap isn't installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request()
        };
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"require\"", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_ne!(code, 0, "{out}");
        assert!(out.contains("w1 can't start sandboxed"), "{out}");
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_preferred_worker_whose_sandbox_cant_start_is_revived_unsandboxed_and_flagged() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let req = ReviveRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap isn't installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request()
        };
        let mut ledger = ledger([kept_worker(&req, "sandbox = \"prefer\"", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains("w1 runs unsandboxed (bubblewrap isn't installed)"),
            "{out}"
        );
        assert_eq!(
            herdr.started()[0].args,
            [
                "--resume",
                "sess-w1",
                "--model",
                "opus",
                "--strict-mcp-config",
                "--mcp-config",
                &mcp_file(&req).display().to_string(),
            ]
        );
        assert_eq!(
            ledger.0["w1"].unsandboxed.as_deref(),
            Some("bubblewrap isn't installed")
        );
    }

    #[test]
    fn an_entry_whose_session_continued_resumes_and_records_the_live_session() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([stub("a", cwd.path())]);
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &continued)
            .unwrap()
            .report();
        assert_eq!(out, "resumed a w1:p1");
        assert_eq!(
            herdr.started()[0].args,
            vec!["--resume", "live", "--model", "opus"]
        );
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("live"));
    }

    #[test]
    fn waits_for_herdr_to_know_the_session_of_a_member_it_reports_ready() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.session_after_gets = 3;
        let mut ledger = ledger([record("a", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!((out.as_str(), code), ("resumed a w1:p1", 0));
        assert_eq!(
            herdr.agent("a").unwrap().session_id.as_deref(),
            Some("sess-a")
        );
    }

    #[test]
    fn a_resumed_member_whose_session_herdr_never_shows_is_a_warning_and_keeps_the_recorded_one() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        // Arrives after about 5s of polls, well past the 1s start timeout.
        herdr.session_after_gets = 25;
        let mut ledger = ledger([record("a", cwd.path())]);
        let req = ReviveRequest {
            start_timeout: Duration::from_secs(1),
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            (
                "warning a: herdr reported no session within 1s; \
                 until herdr shows it, another revive can't tell it's alive\n\
                 resumed a w1:p1",
                0
            )
        );
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("sess-a"));
    }

    #[test]
    fn a_session_read_that_fails_then_works_gives_the_resumed_members_session() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.session_after_gets = 1;
        herdr.failed_gets_after_start = 1;
        let mut ledger = ledger([record("a", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &request());

        assert_eq!((out.as_str(), code), ("resumed a w1:p1", 0));
        assert_eq!(
            herdr.agent("a").unwrap().session_id.as_deref(),
            Some("sess-a")
        );
    }

    #[test]
    fn a_resumed_members_session_is_read_even_when_the_start_used_up_its_timeout() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.ready_without_session = true;
        let mut ledger = ledger([record("a", cwd.path())]);
        let req = ReviveRequest {
            start_timeout: Duration::ZERO,
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!((out.as_str(), code), ("resumed a w1:p1", 0));
    }

    #[test]
    fn a_session_herdr_shows_late_is_recorded_as_the_live_one() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.ready_without_session = true;
        let old = AgentRecord {
            session_id: Some("old".into()),
            ..record("a", cwd.path())
        };
        let mut ledger = ledger([old]);
        // The session continues in another once the resume has started.
        let reads = std::cell::Cell::new(0);
        let live = |session: &str| {
            reads.set(reads.get() + 1);
            match reads.get() {
                // The entry as read, then as saved after the start.
                1 | 2 => session.to_string(),
                _ => "new".into(),
            }
        };
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &live)
            .unwrap()
            .report();
        assert_eq!(out, "resumed a w1:p1");
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("new"));
    }

    #[test]
    fn a_resumed_member_whose_session_cant_be_read_is_a_warning_naming_the_failed_read() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.session_after_gets = 1;
        herdr.agent_get_fails_after_start = true;
        let mut ledger = ledger([record("a", cwd.path())]);
        let req = ReviveRequest {
            start_timeout: Duration::from_secs(1),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            (
                "warning a: could not read its session from herdr: herdr agent get a failed; \
                 loopherd revive --dry-run --name a says whether it's alive\n\
                 resumed a w1:p1",
                0
            )
        );
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("sess-a"));
    }

    #[test]
    fn members_whose_sessions_herdr_never_shows_are_waited_for_together() {
        let cwd = tempfile::tempdir().unwrap();
        let reads = std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let mut herdr = herdr();
        herdr.session_after_gets = u32::MAX;
        herdr.on_agent_get = Some(Box::new({
            let reads = reads.clone();
            move |name| *reads.lock().unwrap().entry(name.to_string()).or_insert(0) += 1
        }));
        let mut ledger = ledger(["a", "b", "c"].map(|name| record(name, cwd.path())));

        let (out, code) = run(&herdr, &mut ledger, &request());

        let never = "herdr reported no session within 10s; \
                     until herdr shows it, another revive can't tell it's alive";
        assert_eq!(
            (out, code),
            (
                format!(
                    "warning a: {never}\nresumed a w1:p1\n\
                     warning b: {never}\nresumed b w1:p2\n\
                     warning c: {never}\nresumed c w1:p3"
                ),
                0
            )
        );
        // The first wait spends the 10s they share, leaving the others one read each.
        let reads = reads.lock().unwrap();
        assert!(reads["a"] > 1, "{reads:?}");
        assert_eq!((reads["b"], reads["c"]), (1, 1));
    }

    #[test]
    fn a_revive_stopped_while_it_waits_for_a_session_has_recorded_the_members_pane() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.session_after_gets = 1;
        herdr.on_agent_get = Some(Box::new(|_| panic!("Ctrl-C")));
        let old = AgentRecord {
            pane_id: "w1:p9".into(),
            ..record("a", cwd.path())
        };
        let mut ledger = ledger([old]);

        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&herdr, &mut ledger, &request())
        }));
        assert!(stopped.is_err());
        herdr.on_agent_get = None;
        let (out, code) = run(&herdr, &mut ledger, &request());

        assert_eq!((out.as_str(), code), ("alive a w1:p1", 0));
        assert_eq!(ledger.0["a"].pane_id, "w1:p1");
    }

    #[test]
    fn a_member_hosted_elsewhere_is_left_alone_and_refused_by_name() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let away = AgentRecord {
            host: Some("laptop".into()),
            ..record("a", cwd.path())
        };
        let mut ledger = ledger([away]);

        let (out, code) = run(&herdr, &mut ledger, &request());
        let named = ReviveRequest {
            name: Some("a".into()),
            ..request()
        };
        let refused = revive(&herdr, &herdr_server(), &mut ledger, &named, &|s| {
            s.to_string()
        });

        assert_eq!((out.as_str(), code), ("", 0));
        assert_eq!(
            format!("{:#}", refused.unwrap_err()),
            "refused: a runs on laptop; run it there"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn an_attended_member_closed_before_the_restart_is_skipped_unless_named() {
        let cwd = tempfile::tempdir().unwrap();
        let closed = AgentRecord {
            attended: Some(Default::default()),
            ..stub("grill-1", cwd.path())
        };
        let gone = Body::Gone {
            pane: Some("w1:p1".into()),
            tab: None,
            workspace: None,
        };
        let at = humantime::parse_rfc3339("2026-11-01T09:00:00Z").unwrap();
        FileMailboxes::at(&own_reports_dir())
            .append("grill-1", &Entry::new(at, gone))
            .unwrap();
        let late = Body::SubagentStop(crate::report::Subagent {
            id: "a1".into(),
            agent_type: "reviewer".into(),
            description: None,
            session: None,
            meta: None,
        });
        FileMailboxes::at(&own_reports_dir())
            .append("grill-1", &Entry::new(at, late))
            .unwrap();
        let mut ledger = ledger([closed]);

        let herdr = herdr();
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &continued)
            .unwrap()
            .report();
        assert_eq!(out, "skipped grill-1: attended, and the human closed it");
        assert!(herdr.started().is_empty());

        let named = ReviveRequest {
            name: Some("grill-1".into()),
            ..request()
        };
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &named, &continued)
            .unwrap()
            .report();
        assert_eq!(out, "resumed grill-1 w1:p1");
    }

    #[test]
    fn startup_revive_skips_an_attended_member_the_human_closed_but_not_one_herdr_lost() {
        let at = humantime::parse_rfc3339("2026-11-01T09:00:00Z").unwrap();
        // What recorded the gone: a herdr event's hook, or a watch seeing the
        // agent vanish with its pane closed or still there.
        enum By {
            Hook(&'static str, &'static str),
            Watch { closed: bool },
        }
        let cases = [
            (
                "pane-closed",
                By::Hook("pane.closed", r#"{"pane_id":"w1:p1"}"#),
            ),
            (
                "tab-closed",
                By::Hook("tab.closed", r#"{"tab_id":"w1:t1"}"#),
            ),
            (
                "ws-closed",
                By::Hook("workspace.closed", r#"{"workspace_id":"w1"}"#),
            ),
            ("watch-closed", By::Watch { closed: true }),
            ("exited", By::Hook("pane.exited", r#"{"pane_id":"w1:p1"}"#)),
            ("watch-shell", By::Watch { closed: false }),
        ];
        for (how, gone) in cases {
            let cwd = tempfile::tempdir().unwrap();
            let name = format!("grill-{how}");
            let grill = AgentRecord {
                attended: Some(Default::default()),
                tab_id: Some("w1:t1".into()),
                ..stub(&name, cwd.path())
            };
            let mut ledger = ledger([grill]);
            let dir = own_reports_dir();
            match gone {
                By::Hook(event, data) => {
                    let json = format!(r#"{{"data":{data}}}"#);
                    let no_shell = |_: &str| Ok(None);
                    crate::pane_event::event_hook(
                        &mut ledger,
                        &FileMailboxes::at(&dir),
                        event,
                        &json,
                        None,
                        at,
                        &no_shell,
                    )
                    .unwrap();
                }
                By::Watch { closed } => {
                    let pane = closed.then_some("w1:p1");
                    crate::pane_event::record_gone_after(
                        &FileMailboxes::at(&dir),
                        &name,
                        at,
                        at,
                        pane,
                    )
                    .unwrap();
                }
            }

            let herdr = herdr();
            let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &continued)
                .unwrap()
                .report();
            let expected = match how {
                "exited" | "watch-shell" => format!("resumed {name} w1:p1"),
                _ => format!("skipped {name}: attended, and the human closed it"),
            };
            assert_eq!(out, expected, "{how}");
        }
    }

    #[test]
    fn a_member_moved_to_another_workspace_resumed_in_a_new_pane_takes_that_pane_as_its_own() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let moved = AgentRecord {
            pane_id: "w3:p2".into(),
            env_pane_id: Some("w2:p1".into()),
            env_pane_shell: Some(Process {
                pid: 20,
                start: 200,
            }),
            ..record("a", cwd.path())
        };
        let mut ledger = ledger([moved]);

        let (out, _) = run(&herdr, &mut ledger, &request());

        assert_eq!(out, "resumed a w1:p1");
        assert!(ledger.0["a"].is_own_pane("w1:p1", &[]));
        assert_eq!(ledger.0["a"].env_pane_id, None);
        assert_eq!(ledger.0["a"].env_pane_shell, None);
    }

    #[test]
    fn an_entry_whose_session_continued_into_a_live_agent_is_alive() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("a"), Some("live"), "w1:p4");
        let mut ledger = ledger([stub("a", cwd.path())]);
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &continued)
            .unwrap()
            .report();
        assert_eq!(out, "alive a w1:p4");
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_live_agent_herdr_still_lists_under_the_stub_is_alive() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("a"), Some("stub"), "w1:p4");
        let mut ledger = ledger([stub("a", cwd.path())]);
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &continued)
            .unwrap()
            .report();
        assert_eq!(out, "alive a w1:p4");
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_retired_entrys_session_is_not_resolved() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let retired = AgentRecord {
            retired: true,
            ..stub("a", cwd.path())
        };
        let mut ledger = ledger([retired]);
        let live = |s: &str| match s {
            "stub" => panic!("resolved a retired entry's session"),
            other => other.to_string(),
        };
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &live)
            .unwrap()
            .report();
        assert_eq!(out, "skipped a: retired");
    }

    #[test]
    fn a_continued_entry_resumed_at_a_dialog_records_the_live_session() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedThenIdle;
        let mut ledger = ledger([stub("a", cwd.path())]);
        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &continued)
            .unwrap()
            .report();
        assert_eq!(out, "blocked a w1:p1");
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("live"));
    }

    #[test]
    fn a_live_agent_on_the_entrys_session_is_alive_and_nothing_starts() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("a"), Some("sess-a"), "w1:p4");
        let mut ledger = ledger([record("a", cwd.path())]);
        let before = ledger.0.clone();
        assert_eq!(
            run(&herdr, &mut ledger, &request()),
            ("alive a w1:p4".into(), 0)
        );
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn waits_for_herdrs_own_resume_to_settle_before_acting() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr().with_resuming_agent("a", "sess-a", "w1:p4");
        herdr.resume_settles_after = Some(3);
        let mut ledger = ledger([record("a", cwd.path())]);
        assert_eq!(
            run(&herdr, &mut ledger, &request()),
            ("alive a w1:p4".into(), 0)
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn stops_without_acting_when_herdr_never_settles() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr().with_resuming_agent("a", "sess-a", "w1:p4");
        herdr.resume_settles_after = None;
        let mut ledger = ledger([record("a", cwd.path())]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(20),
            ..request()
        };
        let err = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "settle: herdr is still launching 1 agent(s) after 20ms"
        );
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn skips_retired_entries_and_entries_whose_cwd_is_gone() {
        let cwd = tempfile::tempdir().unwrap();
        let retired = AgentRecord {
            retired: true,
            ..record("a", cwd.path())
        };
        let no_repo = record("b", &cwd.path().join("gone-repo"));
        let no_worktree = AgentRecord {
            worktree: Some(cwd.path().join("gone-wt")),
            ..record("c", cwd.path())
        };
        let herdr = herdr();
        let mut ledger = ledger([retired, no_repo, no_worktree]);
        let before = ledger.0.clone();
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            format!(
                "skipped a: retired\n\
                 skipped b: cwd {0}/gone-repo is gone\n\
                 skipped c: cwd {0}/gone-wt is gone",
                cwd.path().display()
            )
        );
        assert_eq!(code, 0);
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn a_name_held_under_another_session_is_a_collision_and_never_replaced() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("a"), Some("other"), "w1:p4");
        let mut ledger = ledger([record("a", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "collision a: the name is held by pane w1:p4 under another session"
        );
        assert_eq!(code, 0);
        assert!(herdr.started().is_empty());
        assert_eq!(
            herdr.agent("a").unwrap().session_id.as_deref(),
            Some("other")
        );
    }

    #[test]
    fn a_gone_workspace_is_skipped_and_never_recreated() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w3", "loopherd")]);
        let mut ledger = ledger([record("a", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "skipped a: workspace w1 (loopherd) gone");
        assert_eq!(code, 0);
        assert!(herdr.tabs().is_empty());
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn an_entry_without_a_workspace_id_falls_back_to_its_label() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w3", "loopherd")]);
        let mut ledger = ledger([AgentRecord {
            workspace: String::new(),
            ..record("a", cwd.path())
        }]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "resumed a w3:p1");
        assert_eq!(ledger.0["a"].workspace, "w3");
    }

    #[test]
    fn resumes_in_its_workspace_after_herdr_relabels_it_naming_the_new_label() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "prototype-37-sky-labels")]);
        let mut ledger = ledger([AgentRecord {
            socket: Some(crate::herdr::fake::FAKE_SOCKET.into()),
            ..record("a", cwd.path())
        }]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "warning a: workspace w1 is labeled prototype-37-sky-labels now, not loopherd; \
             resuming there\n\
             resumed a w1:p1"
        );
    }

    #[test]
    fn a_resume_records_the_workspace_s_new_label_so_the_next_one_doesn_t_warn() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "prototype-37-sky-labels")]);
        let mut ledger = ledger([AgentRecord {
            socket: Some(crate::herdr::fake::FAKE_SOCKET.into()),
            ..record("a", cwd.path())
        }]);
        run(&herdr, &mut ledger, &request());
        assert_eq!(
            ledger.0["a"].workspace_label.as_deref(),
            Some("prototype-37-sky-labels")
        );

        let herdr = FakeHerdr::new(&[("w1", "prototype-37-sky-labels")]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "resumed a w1:p1");
    }

    #[test]
    fn an_entry_with_no_socket_and_no_label_skips_its_workspace_id() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "loopherd-dev")]);
        let mut ledger = ledger([AgentRecord {
            workspace_label: None,
            ..record("a", cwd.path())
        }]);
        let before = ledger.0.clone();
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "skipped a: workspace w1 is labeled loopherd-dev, \
             and no label or herdr socket is recorded to show it's the same workspace; \
             if it is, run loopherd revive --name a --same-workspace"
        );
        assert_eq!(code, 0);
        assert!(herdr.started().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn an_entry_with_no_socket_skips_its_workspace_id_under_another_label() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "loopherd-dev")]);
        let mut ledger = ledger([record("a", cwd.path())]);
        let before = ledger.0.clone();
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "skipped a: workspace w1 is labeled loopherd-dev, not loopherd, \
             and no herdr socket is recorded to show it's the same workspace; \
             if it is, label it loopherd again, \
             or run loopherd revive --name a --same-workspace"
        );
        assert_eq!(code, 0);
        assert!(herdr.tabs().is_empty());
        assert!(herdr.started().is_empty());
        assert_eq!(ledger.0, before);
    }

    fn same_workspace(name: &str) -> ReviveRequest {
        ReviveRequest {
            name: Some(name.into()),
            same_workspace: true,
            ..request()
        }
    }

    #[test]
    fn same_workspace_resumes_an_entry_with_no_socket_and_records_the_socket_and_label() {
        for label in [None, Some("loopherd".to_string())] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = FakeHerdr::new(&[("w1", "renamed")]);
            let mut ledger = ledger([AgentRecord {
                workspace_label: label.clone(),
                ..record("a", cwd.path())
            }]);

            let (out, code) = run(&herdr, &mut ledger, &same_workspace("a"));

            assert!(out.ends_with("resumed a w1:p1"), "{label:?}: {out}");
            assert_eq!(code, 0, "{label:?}");
            let a = &ledger.0["a"];
            assert_eq!(
                a.socket.as_deref(),
                Some(Path::new(crate::herdr::fake::FAKE_SOCKET)),
                "{label:?}"
            );
            assert_eq!(a.workspace_label.as_deref(), Some("renamed"), "{label:?}");
        }
    }

    #[test]
    fn same_workspace_still_skips_an_entry_recorded_on_another_servers_socket() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "loopherd-dev")]);
        let mut ledger = ledger([on_socket(record("a", cwd.path()), Some("/run/live.sock"))]);
        let before = ledger.0.clone();

        let (out, code) = run(&herdr, &mut ledger, &same_workspace("a"));

        assert_eq!(
            (out.as_str(), code),
            ("skipped a: recorded on /run/live.sock", 0)
        );
        assert!(herdr.started().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn an_entry_with_no_socket_moved_to_another_workspace_comes_back_with_same_workspace() {
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([record("a", cwd.path())]);
        let moved = serde_json::json!({"data": {
            "previous_pane_id": "w1:p1", "previous_tab_id": "w1:t1", "previous_workspace_id": "w1",
            "pane": {"pane_id": "w2:p1", "tab_id": "w2:t1", "workspace_id": "w2"},
        }});
        crate::pane_event::event_hook(
            &mut ledger,
            &*request().mailboxes,
            "pane.moved",
            &moved.to_string(),
            None,
            SystemTime::now(),
            &|_| Ok(Some(OLD_PROCESS)),
        )
        .unwrap();
        let herdr = FakeHerdr::new(&[("w1", "loopherd"), ("w2", "other")]);

        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "skipped a: workspace w2 is labeled other, \
             and no label or herdr socket is recorded to show it's the same workspace; \
             if it is, run loopherd revive --name a --same-workspace"
        );

        let (out, _) = run(&herdr, &mut ledger, &same_workspace("a"));
        assert_eq!(out, "resumed a w2:p1");
        assert_eq!(ledger.0["a"].workspace, "w2");
        assert_eq!(ledger.0["a"].workspace_label.as_deref(), Some("other"));
    }

    #[test]
    fn a_revive_that_learns_no_socket_skips_a_workspace_its_label_doesn_t_show_is_the_same() {
        for (socket, label, not) in [
            (Some("/run/live.sock"), Some("loopherd"), ", not loopherd"),
            (Some("/run/live.sock"), None, ""),
            (None, Some("loopherd"), ", not loopherd"),
            (None, None, ""),
        ] {
            let cwd = tempfile::tempdir().unwrap();
            let mut herdr = FakeHerdr::new(&[("w1", "loopherd-dev")]);
            herdr.socket = None;
            let mut ledger = ledger([AgentRecord {
                workspace_label: label.map(str::to_string),
                ..on_socket(record("a", cwd.path()), socket)
            }]);
            let before = ledger.0.clone();
            for req in [request(), same_workspace("a")] {
                let (out, code) = run(&herdr, &mut ledger, &req);
                assert_eq!(
                    out,
                    format!(
                        "skipped a: workspace w1 is labeled loopherd-dev{not}, \
                         and herdr didn't say which socket it serves to show it's the same \
                         workspace; set HERDR_SOCKET_PATH and revive it again"
                    )
                );
                assert_eq!(code, 0);
                assert!(herdr.started().is_empty());
                assert_eq!(ledger.0, before);
            }
        }
    }

    #[test]
    fn with_no_matching_pane_resumes_in_a_new_tab_named_for_the_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([AgentRecord {
            pane_id: "w1:p7".into(),
            tab_id: Some("w1:t7".into()),
            ..record("a", cwd.path())
        }]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!((out.as_str(), code), ("resumed a w1:p1", 0));
        assert_eq!(ledger.0["a"].tab_id.as_deref(), Some("w1:t1"));
        let tabs = herdr.tabs();
        assert_eq!(tabs.len(), 1);
        assert_eq!(
            (tabs[0].workspace_id.as_str(), tabs[0].label.as_str()),
            ("w1", "a")
        );
        assert_eq!(tabs[0].cwd, cwd.path());
        let started = herdr.started();
        assert_eq!(started.len(), 1);
        assert_eq!(
            (started[0].name.as_str(), started[0].pane_id.as_str()),
            ("a", "w1:p1")
        );
        assert_eq!(
            started[0].args,
            vec!["--resume", "sess-a", "--model", "opus"]
        );
        assert_eq!(ledger.0["a"].pane_id, "w1:p1");
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("sess-a"));
        assert_eq!(
            ledger.0["a"].socket.as_deref(),
            Some(Path::new(crate::herdr::fake::FAKE_SOCKET))
        );
        assert_eq!(ledger.1, ["a"]);
    }

    const OLD_PROCESS: Process = Process {
        pid: 4242,
        start: 99,
    };

    #[test]
    fn a_mark_its_start_can_t_clear_is_warned_of_without_claiming_no_start_entry() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut ledger = crate::ledger::FileLedger::new(state.path().join("ledger.json"));
        ledger.record(record("a", cwd.path())).unwrap();
        let reports = state.path().join("reports");
        crate::awaiting::mark(&FileMailboxes::at(&reports), "w1:p7", "a").unwrap();
        fs::remove_file(reports.join(".awaiting-w1%3Ap7.lock")).unwrap();
        fs::create_dir(reports.join(".awaiting-w1%3Ap7.lock")).unwrap();

        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(&reports)),
            ..request()
        };

        let out = revive(&herdr(), &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report()
        .0;

        assert!(
            out.starts_with("warning a: its awaiting marks weren't all cleared: "),
            "{out}"
        );
        assert!(out.ends_with("\nresumed a w1:p1"), "{out}");
    }

    #[test]
    fn starting_a_new_claude_clears_the_recorded_process() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([AgentRecord {
            process: Some(OLD_PROCESS),
            ..record("a", cwd.path())
        }]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "resumed a w1:p1");
        assert_eq!(ledger.0["a"].process, None);
    }

    #[test]
    fn a_claim_the_new_claudes_hook_makes_during_the_start_is_kept() {
        for recorded in [None, Some(OLD_PROCESS)] {
            let cwd = tempfile::tempdir().unwrap();
            let mut ledger = crate::ledger::FileLedger::new(cwd.path().join("ledger.json"));
            ledger
                .record(AgentRecord {
                    process: recorded,
                    ..record("a", cwd.path())
                })
                .unwrap();
            let mut herdr = herdr();
            herdr.on_start = Some(crate::process::claims_pane_claude(&ledger, "a"));

            let (out, _) = revive(&herdr, &FakeProcs::pane(), &mut ledger, &request(), &|s| {
                s.to_string()
            })
            .unwrap()
            .report();

            assert_eq!(out, "resumed a w1:p1");
            assert_eq!(ledger.entries().unwrap()["a"].process, Some(CLAIMED));
        }
    }

    #[test]
    fn a_claim_made_in_a_members_old_pane_is_cleared_when_it_starts_in_a_new_one() {
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = crate::ledger::FileLedger::new(cwd.path().join("ledger.json"));
        ledger.record(record("a", cwd.path())).unwrap();
        ledger
            .record(AgentRecord {
                pane_id: "w1:p7".into(),
                ..record("b", cwd.path())
            })
            .unwrap();
        let mut herdr = herdr();
        // While `a` starts, someone resumes `b` by hand in its old pane.
        let by_hand = crate::process::claims_pane_claude(&ledger, "b");
        let once = std::sync::Once::new();
        herdr.on_start = Some(Box::new(move || once.call_once(&by_hand)));

        let (out, _) = revive(&herdr, &FakeProcs::pane(), &mut ledger, &request(), &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert_eq!(out, "resumed a w1:p1\nresumed b w1:p2");
        let b = &ledger.entries().unwrap()["b"];
        assert_eq!((b.pane_id.as_str(), b.process), ("w1:p2", None));
    }

    #[test]
    fn a_member_already_alive_keeps_its_recorded_process() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("a"), Some("sess-a"), "w1:p4");
        let mut ledger = ledger([AgentRecord {
            process: Some(OLD_PROCESS),
            ..record("a", cwd.path())
        }]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "alive a w1:p4");
        assert_eq!(ledger.0["a"].process, Some(OLD_PROCESS));
    }

    #[test]
    fn a_start_the_mailbox_cannot_take_is_a_warning_not_a_failure() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = crate::ledger::NoMailbox(ledger([record("a", cwd.path())]));
        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &|s| {
            s.to_string()
        })
        .unwrap()
        .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "warning a: no start entry in its mailbox: disk full\nresumed a w1:p1",
                0
            )
        );
        assert_eq!(ledger.0.0["a"].pane_id, "w1:p1");
    }

    #[test]
    fn a_revive_records_when_it_restarted_an_attended_member() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = crate::ledger::NoMailbox(ledger([
            AgentRecord {
                attended: Some(Default::default()),
                ..record("a", cwd.path())
            },
            record("b", cwd.path()),
        ]));
        let before = SystemTime::now();

        revive(&herdr, &herdr_server(), &mut ledger, &request(), &|s| {
            s.to_string()
        })
        .unwrap();

        let at = ledger.0.0["a"].restarted_at.as_deref().unwrap();
        assert!(humantime::parse_rfc3339(at).unwrap() >= before, "{at}");
        assert_eq!(ledger.0.0["b"].restarted_at, None);
    }

    #[test]
    fn a_revive_outside_herdr_keeps_the_recorded_socket() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = None;
        let mut ledger = ledger([AgentRecord {
            socket: Some("/run/live.sock".into()),
            process: None,
            ..record("a", cwd.path())
        }]);
        run(&herdr, &mut ledger, &request());
        assert_eq!(ledger.0["a"].pane_id, "w1:p1");
        assert_eq!(
            ledger.0["a"].socket.as_deref(),
            Some(Path::new("/run/live.sock"))
        );
    }

    #[test]
    fn a_revive_that_learns_no_socket_warns_its_stops_cannot_be_matched() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = None;
        let mut ledger = ledger([AgentRecord {
            socket: None,
            ..record("a", cwd.path())
        }]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "warning a: herdr didn't say which socket it serves and none is recorded; \
             set HERDR_SOCKET_PATH and revive it again, or its stops and reports can't be matched to it\n\
             resumed a w1:p1"
        );
    }

    #[test]
    fn reuses_a_restored_shell_pane_in_a_tab_named_for_the_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = ledger([record("a", cwd.path())]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, format!("resumed a {pane}"));
        assert_eq!(herdr.tabs().len(), 1);
        assert_eq!(herdr.started()[0].pane_id, pane);
        assert_eq!(ledger.0["a"].pane_id, pane);
        assert_eq!(ledger.0["a"].tab_id, Some(herdr.tabs()[0].id.clone()));
    }

    /// A member's tab whose first pane, at its cwd and prompt, a view on
    /// `recorded_on` recorded. Returns the view's pane and the member's.
    fn view_beside_member(herdr: &FakeHerdr, cwd: &Path, recorded_on: &str) -> (String, String) {
        let view = herdr.add_tab("w1", "a", cwd, true);
        let tab = herdr.tabs()[0].id.clone();
        let member = herdr.split(&tab, cwd);
        crate::view_pane::restore::record(
            &request().paths.state,
            &crate::view_pane::restore::OpenView {
                pane: view.clone(),
                tab,
                socket: recorded_on.into(),
                beside: None,
                plugin: false,
            },
        )
        .unwrap();
        (view, member)
    }

    #[test]
    fn never_resumes_a_member_in_a_pane_a_view_on_its_socket_recorded() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        let (_, member) = view_beside_member(&herdr, cwd.path(), "/run/dev.sock");
        let mut ledger = ledger([record("a", cwd.path())]);

        let (out, _) = run(&herdr, &mut ledger, &request());

        assert_eq!(out, format!("resumed a {member}"));
    }

    #[test]
    #[cfg(unix)]
    fn never_resumes_a_member_in_a_pane_a_view_recorded_on_its_socket_by_another_path() {
        let cwd = tempfile::tempdir().unwrap();
        let run_dir = tempfile::tempdir().unwrap();
        let socket = run_dir.path().join("herdr.sock");
        std::fs::write(&socket, "").unwrap();
        let link = run_dir.path().join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        let mut herdr = herdr();
        herdr.socket = Some(link);
        let (_, member) = view_beside_member(&herdr, cwd.path(), socket.to_str().unwrap());
        let mut ledger = ledger([record("a", cwd.path())]);

        let (out, _) = run(&herdr, &mut ledger, &request());

        assert_eq!(out, format!("resumed a {member}"));
    }

    #[test]
    fn a_view_recorded_on_another_socket_leaves_its_pane_number_reusable() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        let (pane, _) = view_beside_member(&herdr, cwd.path(), "/run/live.sock");
        let mut ledger = ledger([record("a", cwd.path())]);

        let (out, _) = run(&herdr, &mut ledger, &request());

        assert_eq!(out, format!("resumed a {pane}"));
    }

    #[test]
    #[cfg(unix)]
    fn reuses_a_shell_pane_whose_cwd_is_a_symlink_to_the_entrys_dir() {
        let cwd = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("link");
        std::os::unix::fs::symlink(cwd.path(), &link).unwrap();
        let herdr = herdr();
        let pane = herdr.add_tab("w1", "a", &link, true);
        let mut ledger = ledger([record("a", cwd.path())]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, format!("resumed a {pane}"));
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn opens_a_new_tab_unless_label_cwd_and_shell_prompt_all_match() {
        let cwd = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let near_misses = [
            ("a", elsewhere.path(), true),
            ("b", cwd.path(), true),
            ("a", cwd.path(), false),
        ];
        for (label, pane_cwd, at_prompt) in near_misses {
            let herdr = herdr();
            let busy = herdr.add_tab("w1", label, pane_cwd, at_prompt);
            let mut ledger = ledger([record("a", cwd.path())]);
            let (out, _) = run(&herdr, &mut ledger, &request());
            let started = &herdr.started()[0].pane_id;
            assert_ne!(started, &busy, "{label} {at_prompt}");
            assert_eq!(out, format!("resumed a {started}"));
            assert_eq!(herdr.tabs().len(), 2);
        }
    }

    #[test]
    fn a_resumed_agent_at_a_dialog_is_reported_blocked_and_left_alone() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedThenIdle;
        let mut ledger = ledger([record("a", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!((out.as_str(), code), ("blocked a w1:p1", 0));
        assert_eq!(herdr.agent("a").unwrap().status, AgentStatus::Blocked);
        assert!(herdr.prompts().is_empty());
        assert_eq!(ledger.0["a"].pane_id, "w1:p1");
    }

    #[test]
    fn never_sends_the_opening_prompt_but_says_how_to() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("b"), Some("sess-b"), "w1:p4");
        let unprompted = |name| AgentRecord {
            prompt_sent: false,
            ..record(name, cwd.path())
        };
        let mut ledger = ledger([unprompted("a"), unprompted("b")]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "resumed a w1:p1 (prompt not sent, run loopherd prompt a)\n\
             alive b w1:p4 (prompt not sent, run loopherd prompt b)"
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_failed_start_is_reported_closes_its_new_tab_and_the_run_continues() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr().with_live_agent(Some("b"), Some("sess-b"), "w1:p4");
        herdr.startup = Startup::Fails;
        let mut ledger = ledger([record("a", cwd.path()), record("b", cwd.path())]);
        let before = ledger.0.clone();
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            out,
            "failed a: start: claude exited during startup\nalive b w1:p4"
        );
        assert_eq!(code, 1);
        assert!(herdr.tabs().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn waits_for_a_new_tabs_shell_prompt_before_resuming() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.new_tab_prompt_after = Some(3);
        let mut ledger = ledger([record("a", cwd.path())]);
        assert_eq!(
            run(&herdr, &mut ledger, &request()),
            ("resumed a w1:p1".into(), 0)
        );
        assert_eq!(herdr.started().len(), 1);
    }

    #[test]
    fn a_new_tab_whose_shell_never_reaches_its_prompt_fails_start_and_closes() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.new_tab_prompt_after = None;
        let mut ledger = ledger([record("a", cwd.path())]);
        let before = ledger.0.clone();
        let req = ReviveRequest {
            start_timeout: Duration::from_millis(20),
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            (
                "failed a: start: pane w1:p1 shell not at its prompt after 20ms",
                1
            )
        );
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn dry_run_says_what_it_would_do_and_changes_nothing() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("c"), Some("sess-c"), "w1:p9");
        let pane = herdr.add_tab("w1", "b", cwd.path(), true);
        let mut ledger = ledger([
            record("a", cwd.path()),
            record("b", cwd.path()),
            record("c", cwd.path()),
        ]);
        let before = ledger.0.clone();
        let req = ReviveRequest {
            dry_run: true,
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            out,
            format!(
                "would resume a in a new tab in workspace loopherd\n\
                 would resume b in pane {pane}\n\
                 alive c w1:p9"
            )
        );
        assert_eq!(code, 0);
        assert_eq!(herdr.tabs().len(), 1);
        assert!(herdr.started().is_empty());
        assert_eq!(ledger.0, before);
        assert!(ledger.1.is_empty());
    }

    #[test]
    fn name_limits_the_run_to_one_entry() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([record("a", cwd.path()), record("b", cwd.path())]);
        let req = ReviveRequest {
            name: Some("b".into()),
            ..request()
        };
        assert_eq!(
            run(&herdr, &mut ledger, &req),
            ("resumed b w1:p1".into(), 0)
        );
        assert_eq!(herdr.started().len(), 1);

        let req = ReviveRequest {
            name: Some("ghost".into()),
            ..request()
        };
        let err = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap_err();
        assert_eq!(format!("{err:#}"), "ghost is not in the ledger");
    }

    /// Lead `name` of herd `h`, as `loopherd lead` keeps and records it.
    fn lead(name: &str, cwd: &Path) -> AgentRecord {
        let mut record = unkept_lead(name, cwd);
        let at = LEADS.with_borrow_mut(|leads| {
            leads.push(name.into());
            leads.len() - 1
        });
        record.process = Some(Process {
            pid: LEAD_CLAUDES + u32::try_from(at).unwrap(),
            start: LEAD_CLAUDE_START,
        });
        let kept = sandbox::Lead {
            herd: "h".into(),
            args: record.claude_args.clone(),
            path: None,
        };
        sandbox::prepare(&own_paths(), name, &kept, || {
            Ok(crate::sandbox::Sockets::Blocked)
        })
        .unwrap();
        record
    }

    /// A lead started before loopherd kept leads in its config dir, in the
    /// worktree its herd puts it in; `cwd` is where the ledger says it runs,
    /// which revive doesn't trust.
    fn unkept_lead(name: &str, cwd: &Path) -> AgentRecord {
        let worktree = worktree_path(&own_repo(), name);
        std::fs::create_dir_all(&worktree).unwrap();
        AgentRecord {
            worktree: Some(worktree),
            role: Some(crate::ledger::Role::Lead),
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            herd: Some("h".into()),
            ..record(name, cwd)
        }
    }

    /// Holds `lead`'s watch lock in `dir` as a running watch would.
    fn hold_watch(dir: &Path, lead: &str) -> crate::lock::Lock {
        let file = std::fs::File::create(crate::watch::lead_lock_path(dir, lead)).unwrap();
        crate::lock::Lock::try_take(file).unwrap().unwrap()
    }

    fn rearmed(lead: &str) -> Vec<(String, String)> {
        vec![(lead.into(), REARM_PROMPT.into())]
    }

    /// `name` reported a handoff, wrote its file, then stopped finished.
    fn hand_off(req: &ReviveRequest, name: &str, error: Option<&str>) {
        let file = crate::handoff::path(&req.paths.state, name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "at step 3").unwrap();
        let stop = crate::report::Stop {
            background: crate::report::Tally::Known(Default::default()),
            crons: crate::report::Tally::Known(0),
            error: error.map(str::to_string),
            session: None,
            context: None,
            limit: None,
            window: None,
        };
        for body in [
            Body::Handoff {
                text: "at step 3".into(),
            },
            Body::Stop(stop),
        ] {
            req.mailboxes
                .append(name, &Entry::new(SystemTime::now(), body))
                .unwrap();
        }
    }

    fn alive_lead() -> (tempfile::TempDir, FakeHerdr, MemLedger) {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let ledger = ledger([lead("lead-h", cwd.path())]);
        (cwd, herdr, ledger)
    }

    #[test]
    fn a_lead_whose_restart_is_running_is_not_prompted_until_it_ends() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();
        let running = restart::take(&req.paths.state, "lead-h", "restart")
            .unwrap()
            .unwrap();

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            out,
            "alive lead-h w1:p4 (a restart of lead-h is running, so not prompted)"
        );
        assert!(herdr.prompts().is_empty());
        drop(running);
        run(&herdr, &mut ledger, &req);
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_with_a_self_restart_waiting_is_not_prompted() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();
        hand_off(&req, "lead-h", None);
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            out,
            "alive lead-h w1:p4 (lead-h handed off, so not prompted: \
             loopherd restart lead-h once its herd resumes)"
        );
        assert!(herdr.prompts().is_empty());
        assert!(
            restart::take(&req.paths.state, "lead-h", "restart")
                .unwrap()
                .is_some(),
            "revive kept the restart lock"
        );
    }

    #[test]
    fn a_lead_revived_mid_turn_with_a_self_restart_waiting_is_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        let file = crate::handoff::path(&req.paths.state, "lead-h");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "at step 3").unwrap();
        for body in [
            Body::Handoff {
                text: "at step 3".into(),
            },
            Body::Start { resumed: true },
        ] {
            req.mailboxes
                .append("lead-h", &Entry::new(SystemTime::now(), body))
                .unwrap();
        }
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(out, "resumed lead-h w1:p1 (prompted to re-arm its watch)");
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_whose_stop_after_its_handoff_failed_is_prompted_with_a_self_restart_waiting() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();
        hand_off(&req, "lead-h", Some("overloaded"));
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(out, "alive lead-h w1:p4 (prompted to re-arm its watch)");
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_its_waiter_restarts_while_revive_runs_is_not_prompted() {
        let (_cwd, mut herdr, mut ledger) = alive_lead();
        let req = request();
        hand_off(&req, "lead-h", None);
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();
        let handoff = crate::handoff::path(&req.paths.state, "lead-h");
        let mailboxes = FileMailboxes::at(&own_reports_dir());
        herdr.on_agents = Some(Box::new(move || {
            if handoff.exists() {
                fs::remove_file(&handoff).unwrap();
                let fresh = Entry::new(SystemTime::now(), Body::Start { resumed: false });
                mailboxes.append("lead-h", &fresh).unwrap();
            }
        }));

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            out,
            "alive lead-h w1:p4 (lead-h was restarted during this revive, so not prompted)"
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_with_a_self_restart_waiting_and_a_restart_running_is_not_prompted() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();
        hand_off(&req, "lead-h", Some("overloaded"));
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();
        let _running = restart::take(&req.paths.state, "lead-h", "restart")
            .unwrap()
            .unwrap();

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            out,
            "alive lead-h w1:p4 (a restart of lead-h is running, so not prompted)"
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn revive_holds_the_restart_lock_while_it_prompts_a_lead_with_a_self_restart_waiting() {
        use std::sync::{Arc, Mutex};
        let (_cwd, mut herdr, mut ledger) = alive_lead();
        let req = request();
        hand_off(&req, "lead-h", Some("overloaded"));
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();
        let state = req.paths.state.clone();
        let free = Arc::new(Mutex::new(None));
        let seen = free.clone();
        herdr.on_prompt = Some(Box::new(move |_| {
            let lock = restart::take(&state, "lead-h", "restart").unwrap();
            *seen.lock().unwrap() = Some(lock.is_some());
        }));

        run(&herdr, &mut ledger, &req);

        assert_eq!(*free.lock().unwrap(), Some(false));
    }

    #[test]
    fn revive_marks_the_restart_lock_it_held_as_a_revives_for_a_waiter() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();
        hand_off(&req, "lead-h", Some("overloaded"));
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();

        run(&herdr, &mut ledger, &req);

        assert!(req.paths.state.join("restarts/lead-h.revive").is_file());
    }

    #[test]
    fn revive_marks_the_restart_lock_it_held_with_no_waiter_running() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();

        run(&herdr, &mut ledger, &req);

        assert!(req.paths.state.join("restarts/lead-h.revive").is_file());
    }

    #[test]
    fn a_dry_run_leaves_no_revive_mark_on_the_restart_lock() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = ReviveRequest {
            dry_run: true,
            ..request()
        };

        run(&herdr, &mut ledger, &req);

        assert!(!req.paths.state.join("restarts/lead-h.revive").exists());
    }

    #[test]
    fn a_lead_restarted_while_revive_runs_is_not_prompted() {
        let (_cwd, mut herdr, mut ledger) = alive_lead();
        let req = request();
        let mailboxes = FileMailboxes::at(&own_reports_dir());
        herdr.on_agents = Some(Box::new(move || {
            let fresh = Entry::new(SystemTime::now(), Body::Start { resumed: false });
            mailboxes.append("lead-h", &fresh).unwrap();
        }));

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            out,
            "alive lead-h w1:p4 (lead-h was restarted during this revive, so not prompted)"
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_started_afresh_before_revive_ran_is_prompted() {
        let (_cwd, herdr, mut ledger) = alive_lead();
        let req = request();
        let earlier = SystemTime::now() - Duration::from_secs(60);
        req.mailboxes
            .append(
                "lead-h",
                &Entry::new(earlier, Body::Start { resumed: false }),
            )
            .unwrap();

        run(&herdr, &mut ledger, &req);

        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn revive_holds_a_leads_restart_lock_while_it_prompts_it() {
        use std::sync::{Arc, Mutex};
        let (_cwd, mut herdr, mut ledger) = alive_lead();
        let req = request();
        let state = req.paths.state.clone();
        let free = Arc::new(Mutex::new(None));
        let seen = free.clone();
        herdr.on_prompt = Some(Box::new(move |_| {
            let lock = restart::take(&state, "lead-h", "restart").unwrap();
            *seen.lock().unwrap() = Some(lock.is_some());
        }));

        run(&herdr, &mut ledger, &req);

        assert_eq!(*free.lock().unwrap(), Some(false));
    }

    #[test]
    fn an_alive_lead_whose_handoff_is_waiting_is_not_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        hand_off(&req, "lead-h", None);
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p4 (lead-h handed off, so not prompted: \
                 loopherd restart lead-h once its herd resumes)",
                0
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    /// Runs `name`'s restart against `ledger`, which never moves its session.
    fn restart_unmoved(
        herdr: &FakeHerdr,
        ledger: &mut MemLedger,
        req: &ReviveRequest,
        name: &str,
        resume_only: bool,
    ) -> Result<String> {
        let restart = restart::RestartRequest {
            live: &|s| s.to_string(),
            backgrounded: &|_, _| None,
            name,
            force: false,
            resume_only,
            own_pane: None,
            own_lineage: &[],
            pane_shell: &|_| Ok(None),
            state: &req.paths.state,
            mailboxes: &*req.mailboxes,
            handoffs: &*req.handoffs,
            paths: &req.paths,
            procs: &FakeProcs::pane(),
            guard: &sandbox::Guard::new(req.paths.clone(), None),
            settle_timeout: Duration::from_millis(20),
            poll: Duration::from_millis(1),
        };
        restart::restart(herdr, ledger, &restart, SystemTime::now())
    }

    #[test]
    fn after_a_timed_out_restart_and_its_resume_prompt_only_run_revive_prompts_normally() {
        for (name, is_lead) in [("lead-h", true), ("w-1", false)] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr().with_live_agent(Some(name), Some(&format!("sess-{name}")), "w1:p4");
            let mut member = match is_lead {
                true => lead(name, cwd.path()),
                false => record(name, cwd.path()),
            };
            if is_lead {
                let settings = crate::sandbox::settings_file(&own_paths(), name);
                member.claude_args = vec![
                    "--settings".into(),
                    settings.display().to_string(),
                    "--strict-mcp-config".into(),
                    "--mcp-config".into(),
                    settings.with_extension("mcp.json").display().to_string(),
                ];
            }
            member.pane_id = "w1:p4".into();
            member.socket = Some(crate::herdr::fake::FAKE_SOCKET.into());
            let mut ledger = ledger([member]);
            let req = request();
            hand_off(&req, name, None);

            let timed_out = restart_unmoved(&herdr, &mut ledger, &req, name, false).unwrap_err();
            assert!(
                format!("{timed_out:#}").contains(&format!(
                    "run: loopherd restart --resume-prompt-only '{name}'"
                )),
                "{timed_out:#}"
            );
            restart_unmoved(&herdr, &mut ledger, &req, name, true).unwrap();
            let before = herdr.prompts().len();

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert!(!out.contains("handed off"), "{name}: {out}");
            assert_eq!(code, 0, "{name}: {out}");
            let after = herdr.prompts()[before..].to_vec();
            match is_lead {
                true => {
                    assert_eq!(out, "alive lead-h w1:p4 (prompted to re-arm its watch)");
                    assert_eq!(after, rearmed("lead-h"));
                }
                false => {
                    assert_eq!(out, "alive w-1 w1:p4");
                    assert!(after.is_empty(), "{after:?}");
                }
            }
        }
    }

    #[test]
    fn after_a_timed_out_restart_a_member_revive_resumed_is_not_taken_as_cleared() {
        let cwd = tempfile::tempdir().unwrap();
        let mut member = record("w-1", cwd.path());
        member.pane_id = "w1:p4".into();
        member.socket = Some(crate::herdr::fake::FAKE_SOCKET.into());
        let mut ledger = ledger([member]);
        let req = request();
        hand_off(&req, "w-1", None);
        let alive = herdr().with_live_agent(Some("w-1"), Some("sess-w-1"), "w1:p4");
        restart_unmoved(&alive, &mut ledger, &req, "w-1", false).unwrap_err();
        let noted = || req.mailboxes.marks().exists("w-1", restart::CLEAR_SENT);
        assert!(noted());

        let (out, code) = run(&herdr(), &mut ledger, &req);

        assert!(out.starts_with("resumed w-1 "), "{out}");
        assert_eq!(code, 0, "{out}");
        assert!(!noted());
    }

    #[test]
    fn a_lead_revive_resumes_whose_handoff_is_waiting_is_not_prompted_and_keeps_it() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        hand_off(&req, "lead-h", None);
        // The start a file ledger writes when revive resumes it; the mem ledger writes none.
        let resumed = Entry::new(SystemTime::now(), Body::Start { resumed: true });
        req.mailboxes.append("lead-h", &resumed).unwrap();
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            (
                "resumed lead-h w1:p1 (lead-h handed off, so not prompted: \
                 loopherd restart lead-h once its herd resumes)",
                0
            )
        );
        assert!(herdr.prompts().is_empty());
        let file = crate::handoff::path(&req.paths.state, "lead-h");
        assert_eq!(fs::read_to_string(file).unwrap(), "at step 3");
    }

    #[test]
    fn a_dry_run_would_not_prompt_a_lead_whose_handoff_is_waiting() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            dry_run: true,
            ..request()
        };
        hand_off(&req, "lead-h", None);
        let (out, _) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            out,
            "would resume lead-h in a new tab in workspace loopherd (lead-h handed off, so would not prompt: \
             loopherd restart lead-h once its herd resumes)"
        );
    }

    #[test]
    fn a_lead_whose_stop_after_its_handoff_failed_is_prompted_as_before() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        hand_off(&req, "lead-h", Some("overloaded"));
        let (out, _) = run(&herdr, &mut ledger, &req);
        assert_eq!(out, "alive lead-h w1:p4 (prompted to re-arm its watch)");
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_whose_clean_stop_follows_a_handoff_file_since_consumed_is_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        hand_off(&req, "lead-h", None);
        fs::remove_file(crate::handoff::path(&req.paths.state, "lead-h")).unwrap();
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_worker_whose_handoff_is_waiting_is_named_for_a_restart() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([record("w", cwd.path())]);
        let req = request();
        hand_off(&req, "w", None);
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            (
                "resumed w w1:p1 (w handed off, so not prompted: loopherd restart w)",
                0
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    /// lead-h's claimed Claude, pid 30 of [`FakeProcs::pane`].
    const CLAIMED: Process = Process {
        pid: 30,
        start: 300,
    };

    /// lead-h, alive with its own shell, its claimed Claude running `args`.
    struct LiveLead {
        herdr: FakeHerdr,
        procs: FakeProcs,
        ledger: MemLedger,
        state: tempfile::TempDir,
        _cwd: tempfile::TempDir,
    }

    fn live_lead(args: Option<&[&str]>) -> LiveLead {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = lead_herdr(Some(20));
        herdr.socket = Some("/run/dev.sock".into());
        let mut procs = FakeProcs::pane();
        if let Some(args) = args {
            procs.set_cmdline(30, args);
        }
        let mut record = dev(lead("lead-h", cwd.path()));
        record.process = Some(CLAIMED);
        LiveLead {
            herdr,
            procs,
            ledger: ledger([record]),
            state: tempfile::tempdir().unwrap(),
            _cwd: cwd,
        }
    }

    /// As herdr resumes it.
    const BARE: &[&str] = &[CLAUDE, "--resume", "sess-lead-h"];

    impl LiveLead {
        fn by_hand(&self) -> ReviveRequest {
            ReviveRequest {
                startup: None,
                server: None,
                ..startup(self.state.path())
            }
        }

        fn revive(&mut self, req: &ReviveRequest) -> (String, i32) {
            revive(&self.herdr, &self.procs, &mut self.ledger, req, &|s| {
                s.to_string()
            })
            .unwrap()
            .report()
        }

        fn notes(&self) -> Vec<String> {
            notes(self.state.path(), "lead-h")
        }
    }

    /// What a bare lead-h's line says first.
    fn outside() -> String {
        format!(
            "running outside its sandbox: its Claude, pid 30, was started without --settings {}; \
             quit its Claude, then run loopherd revive --name lead-h",
            own_settings_file("lead-h").display()
        )
    }

    fn set_lead_switch(switch: &str) {
        let herd = own_paths().config_dir().join("herds/h.toml");
        fs::write(
            herd,
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\n{switch}\n",
                own_repo()
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_bare_resumed_lead_is_reported_outside_its_sandbox_and_not_prompted() {
        for by_hand in [true, false] {
            let mut lead = live_lead(Some(BARE));
            let req = match by_hand {
                true => lead.by_hand(),
                false => startup(lead.state.path()),
            };

            let (out, code) = lead.revive(&req);

            let line = format!(
                "alive lead-h w1:p1 ({}; not prompted to re-arm its watch)",
                outside()
            );
            assert_eq!((out.as_str(), code), (line.as_str(), 1));
            assert!(lead.herdr.prompts().is_empty());
            let noted = match by_hand {
                true => vec![],
                false => vec![format!("herdr's startup revive: {line}")],
            };
            assert_eq!(lead.notes(), noted);
        }
    }

    #[test]
    fn a_dry_run_says_a_bare_lead_would_not_be_prompted() {
        let mut lead = live_lead(Some(BARE));
        let req = ReviveRequest {
            dry_run: true,
            ..lead.by_hand()
        };

        let (out, code) = lead.revive(&req);

        let line = format!(
            "alive lead-h w1:p1 ({}; would not prompt to re-arm its watch)",
            outside()
        );
        assert_eq!((out, code), (line, 1));
    }

    #[test]
    fn a_live_lead_with_its_settings_is_prompted_as_before() {
        let args = sandboxed_args("lead-h");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut lead = live_lead(Some(&args));

        let (out, code) = lead.revive(&lead.by_hand());

        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(lead.herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_whose_command_line_cant_be_judged_is_prompted_and_its_line_says_so() {
        let unreadable = "can't read the command line of its Claude, pid 30";
        for (args, process, why) in [
            (None, Some(CLAIMED), unreadable),
            // As an exited process not yet reaped reads.
            (Some(&[][..]), Some(CLAIMED), unreadable),
            (
                None,
                None,
                "no Claude process is claimed for it, and none is in pane w1:p1's foreground",
            ),
        ] {
            let mut lead = live_lead(args);
            lead.ledger.0.get_mut("lead-h").unwrap().process = process;

            let (out, code) = lead.revive(&lead.by_hand());

            let line = format!(
                "alive lead-h w1:p1 (prompted to re-arm its watch; its sandbox couldn't be \
                 checked: {why})"
            );
            assert_eq!((out, code), (line, 0));
            assert_eq!(lead.herdr.prompts(), rearmed("lead-h"));
        }
    }

    #[test]
    fn a_lead_whose_new_claude_is_never_claimed_is_prompted_once_the_boot_wait_ends() {
        let mut lead = live_lead(Some(BARE));
        lead.ledger.0.get_mut("lead-h").unwrap().process = Some(Process {
            pid: 30,
            start: 299,
        });
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(20),
            ..lead.by_hand()
        };

        let (out, code) = lead.revive(&req);

        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (prompted to re-arm its watch; its sandbox couldn't be \
                 checked: its claimed Claude, pid 30, has ended, and none is in pane w1:p1's \
                 foreground)",
                0
            )
        );
    }

    /// lead-h's Claude before herdr's restart, which has ended.
    const ENDED: Process = Process {
        pid: 30,
        start: 299,
    };

    /// Names `old`, the Claude from before herdr's restart, as lead-h's until
    /// read `claimed_on`.
    struct ClaimedLate {
        ledger: MemLedger,
        old: Process,
        claimed_on: u32,
        reads: std::cell::Cell<u32>,
    }

    impl Ledger for ClaimedLate {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            self.reads.set(self.reads.get() + 1);
            let mut entries = self.ledger.entries()?;
            if self.reads.get() < self.claimed_on {
                entries.get_mut("lead-h").unwrap().process = Some(self.old);
            }
            Ok(entries)
        }
        fn record(&mut self, record: AgentRecord) -> Result<()> {
            self.ledger.record(record)
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.ledger.update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.ledger.remove_herd(herd, before)
        }
        fn started(
            &mut self,
            mailboxes: &dyn Mailboxes,
            name: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.ledger.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_bare_lead_whose_hook_claims_it_during_the_revive_is_judged_not_prompted() {
        let lead = live_lead(Some(BARE));
        let req = ReviveRequest {
            settle_timeout: Duration::from_secs(60),
            ..lead.by_hand()
        };
        let mut ledger = ClaimedLate {
            ledger: lead.ledger,
            old: ENDED,
            claimed_on: 3,
            reads: Default::default(),
        };

        let revived = revive(&lead.herdr, &lead.procs, &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap();

        assert!(revived.lines[0].contains(&outside()), "{revived:?}");
        assert!(lead.herdr.prompts().is_empty());
    }

    #[test]
    fn a_startup_revive_notes_a_bare_lead_whose_handoff_waits() {
        let mut lead = live_lead(Some(BARE));
        let req = startup(lead.state.path());
        hand_off(&req, "lead-h", None);

        let (out, code) = lead.revive(&req);

        let line = format!(
            "alive lead-h w1:p1 ({}; lead-h handed off, so not prompted: loopherd restart lead-h \
             once its herd resumes)",
            outside()
        );
        assert_eq!((out.as_str(), code), (line.as_str(), 1));
        assert!(lead.herdr.prompts().is_empty());
        assert_eq!(lead.notes(), [format!("herdr's startup revive: {line}")]);
    }

    #[test]
    fn a_startup_revive_judges_a_bare_lead_whose_handoff_waits_once_herdr_starts_its_pane() {
        let lead = live_lead(Some(BARE));
        let req = ReviveRequest {
            settle_timeout: Duration::from_secs(60),
            ..startup(lead.state.path())
        };
        hand_off(&req, "lead-h", None);
        lead.herdr.resume_pending("w1:p1", Some(3), 0);
        let mut ledger = ClaimedLate {
            ledger: lead.ledger,
            old: ENDED,
            claimed_on: 6,
            reads: Default::default(),
        };

        let (out, code) = revive(&lead.herdr, &lead.procs, &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        let line = format!(
            "alive lead-h w1:p1 ({}; lead-h handed off, so not prompted: loopherd restart lead-h \
             once its herd resumes)",
            outside()
        );
        assert_eq!((out.as_str(), code), (line.as_str(), 1));
        assert_eq!(
            notes(lead.state.path(), "lead-h"),
            [format!("herdr's startup revive: {line}")]
        );
    }

    #[test]
    fn a_bare_lead_is_not_prompted_on_the_claim_of_its_old_claude_still_exiting() {
        let mut lead = live_lead(Some(BARE));
        // Orphaned by herdr's restart, and launched with its settings.
        let old = Process { pid: 77, start: 50 };
        lead.procs.add(old.pid, CLAUDE, 1, old.start);
        let args = sandboxed_args("lead-h");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        lead.procs.set_cmdline(old.pid, &args);
        let req = ReviveRequest {
            settle_timeout: Duration::from_secs(60),
            ..lead.by_hand()
        };
        let mut ledger = ClaimedLate {
            ledger: lead.ledger,
            old,
            claimed_on: 4,
            reads: Default::default(),
        };

        let (out, code) = revive(&lead.herdr, &lead.procs, &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert!(out.contains(&outside()), "{out}");
        assert_eq!(code, 1);
        assert!(lead.herdr.prompts().is_empty());
    }

    #[test]
    fn a_claim_outside_the_leads_pane_doesnt_vouch_for_its_sandbox() {
        let mut lead = live_lead(Some(BARE));
        lead.procs.add(77, CLAUDE, 1, 50);
        lead.ledger.0.get_mut("lead-h").unwrap().process = Some(Process { pid: 77, start: 50 });
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(20),
            ..lead.by_hand()
        };

        let (out, code) = lead.revive(&req);

        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (prompted to re-arm its watch; its sandbox couldn't be \
                 checked: its claimed Claude, pid 77, doesn't run in pane w1:p1, and none is in \
                 pane w1:p1's foreground)",
                0
            )
        );
    }

    /// The Claude from before herdr's restart, which [`unclaimed_lead`] leaves exiting.
    const EXITING: Process = Process { pid: 77, start: 50 };

    /// [`live_lead`] whose pane runs Claude 30 with `args`, which no hook has
    /// claimed: the ledger names `claimed`.
    fn unclaimed_lead(args: Option<&[&str]>, claimed: Option<Process>) -> LiveLead {
        let mut lead = live_lead(args);
        // Orphaned by herdr's restart, and launched with its settings.
        lead.procs.add(EXITING.pid, CLAUDE, 1, EXITING.start);
        let old = sandboxed_args("lead-h");
        let old: Vec<_> = old.iter().map(String::as_str).collect();
        lead.procs.set_cmdline(EXITING.pid, &old);
        lead.ledger.0.get_mut("lead-h").unwrap().process = claimed;
        lead.herdr.set_foreground_pids("w1:p1", &[30]);
        lead
    }

    /// A revive by hand that waits only briefly for a claim.
    fn impatient(lead: &LiveLead) -> ReviveRequest {
        ReviveRequest {
            settle_timeout: Duration::from_millis(20),
            ..lead.by_hand()
        }
    }

    #[test]
    fn an_unclaimed_bare_lead_whose_old_claude_is_still_exiting_is_not_prompted() {
        let mut lead = unclaimed_lead(Some(BARE), Some(EXITING));

        let (out, code) = lead.revive(&impatient(&lead));

        let line = format!(
            "alive lead-h w1:p1 ({}; not prompted to re-arm its watch)",
            outside()
        );
        assert_eq!((out, code), (line, 1));
        assert!(lead.herdr.prompts().is_empty());
    }

    #[test]
    fn an_unclaimed_bare_lead_whose_hook_never_claims_is_not_prompted() {
        for claimed in [Some(ENDED), None] {
            let mut lead = unclaimed_lead(Some(BARE), claimed);

            let (out, code) = lead.revive(&impatient(&lead));

            let line = format!(
                "alive lead-h w1:p1 ({}; not prompted to re-arm its watch)",
                outside()
            );
            assert_eq!((out, code), (line, 1), "{claimed:?}");
            assert!(lead.herdr.prompts().is_empty(), "{claimed:?}");
        }
    }

    #[test]
    fn an_unclaimed_lead_with_its_settings_is_prompted_with_nothing_said_of_its_sandbox() {
        let args = sandboxed_args("lead-h");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut lead = unclaimed_lead(Some(&args), Some(ENDED));

        let (out, code) = lead.revive(&impatient(&lead));

        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(lead.herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn an_unclaimed_lead_whose_claude_cant_be_told_is_prompted_and_its_line_says_so() {
        let ended = "its claimed Claude, pid 30, has ended, and";
        let unread = format!("{ended} what runs in pane w1:p1 can't be read");
        type Arrange = fn(&mut LiveLead);
        let cases: [(Arrange, String); 6] = [
            (
                |lead| lead.herdr.set_foreground_pids("w1:p1", &[20]),
                format!("{ended} none is in pane w1:p1's foreground"),
            ),
            (
                |lead| {
                    lead.procs.add(31, CLAUDE, 20, 310);
                    lead.procs.set_cmdline(31, BARE);
                    lead.herdr.set_foreground_pids("w1:p1", &[30, 31]);
                },
                format!("{ended} 2 are in pane w1:p1's foreground"),
            ),
            // A pane at its prompt lists its shell, so an empty list wasn't read.
            (
                |lead| lead.herdr.set_foreground_pids("w1:p1", &[]),
                unread.clone(),
            ),
            (|lead| lead.herdr.hang_pane_pids = true, unread.clone()),
            // As from a sandbox's own pid namespace.
            (
                |lead| {
                    lead.procs.0.remove(&20);
                },
                unread,
            ),
            (
                |lead| {
                    lead.procs.1.remove(&30);
                },
                "can't read the command line of its Claude, pid 30".into(),
            ),
        ];
        for (arrange, why) in cases {
            let mut lead = unclaimed_lead(Some(BARE), Some(ENDED));
            arrange(&mut lead);

            let (out, code) = lead.revive(&impatient(&lead));

            let line = format!(
                "alive lead-h w1:p1 (prompted to re-arm its watch; its sandbox couldn't be \
                 checked: {why})"
            );
            assert_eq!((out, code), (line, 0));
            assert_eq!(lead.herdr.prompts(), rearmed("lead-h"));
        }
    }

    /// [`unclaimed_lead`] whose pane shows `first` for `reads` reads, then its Claude.
    fn starting_lead(
        args: &[&str],
        claimed: Option<Process>,
        first: &[u32],
        reads: u32,
    ) -> LiveLead {
        let lead = unclaimed_lead(Some(args), claimed);
        lead.herdr.set_foreground_pids("w1:p1", first);
        lead.herdr.set_foreground_pids_after("w1:p1", reads, &[30]);
        lead
    }

    fn patient(req: ReviveRequest) -> ReviveRequest {
        ReviveRequest {
            settle_timeout: Duration::from_secs(60),
            ..req
        }
    }

    #[test]
    fn an_unclaimed_bare_lead_whose_claude_starts_during_the_revive_is_not_prompted() {
        let held = format!(
            "alive lead-h w1:p1 ({}; not prompted to re-arm its watch)",
            outside()
        );
        // Its Claude shows in the wait, or only once that is over: after a stale
        // claim's limit, or in a pane that couldn't be read, between two prompts.
        for (claimed, first, reads, limit, refusals) in [
            (None, &[20][..], 3, 60_000, 0),
            (Some(ENDED), &[20], 1, 0, 0),
            (Some(EXITING), &[20], 1, 0, 0),
            (None, &[], 2, 60_000, 1),
        ] {
            let mut lead = starting_lead(BARE, claimed, first, reads);
            lead.herdr.resume_pending("w1:p1", Some(0), 2);
            let req = ReviveRequest {
                settle_timeout: Duration::from_millis(limit),
                ..startup(lead.state.path())
            };

            let (out, code) = lead.revive(&req);

            assert_eq!((&out, code), (&held, 1), "{claimed:?} {first:?}");
            assert!(lead.herdr.prompts().is_empty(), "{claimed:?} {first:?}");
            assert_eq!(lead.herdr.boot_refusals(), [refusals]);
            assert_eq!(lead.notes(), [format!("herdr's startup revive: {held}")]);
        }
    }

    #[test]
    fn an_unclaimed_lead_that_may_run_is_prompted_once_its_claude_starts() {
        let args = sandboxed_args("lead-h");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        for (args, switch, says) in [
            (&args[..], "", String::new()),
            (BARE, "sandbox = \"prefer\"", format!("{}; ", outside())),
        ] {
            for (first, reads) in [(&[20][..], 3), (&[], 2)] {
                let mut lead = starting_lead(args, None, first, reads);
                lead.herdr.resume_pending("w1:p1", Some(0), 2);
                let req = patient(lead.by_hand());
                set_lead_switch(switch);

                let (out, code) = lead.revive(&req);

                let line = format!("alive lead-h w1:p1 ({says}prompted to re-arm its watch)");
                assert_eq!((out, code), (line, 0));
                assert_eq!(lead.herdr.prompts(), rearmed("lead-h"));
            }
        }
    }

    #[test]
    fn an_unclaimed_lead_whose_claude_hasnt_started_isnt_waited_for_in_a_dry_run_or_a_question() {
        let unread = "its sandbox couldn't be checked: no Claude process is claimed for it, and \
                      none is in pane w1:p1's foreground";
        for dry_run in [true, false] {
            let mut lead = unclaimed_lead(Some(BARE), None);
            lead.herdr.set_foreground_pids("w1:p1", &[20]);
            if !dry_run {
                lead.herdr.set_status("lead-h", AgentStatus::Blocked);
            }
            let req = ReviveRequest {
                dry_run,
                ..patient(lead.by_hand())
            };
            let began = Instant::now();

            let (out, code) = lead.revive(&req);

            let held = match dry_run {
                true => format!("would prompt: {REARM_PROMPT}"),
                false => ASKS.to_string(),
            };
            let line = format!("alive lead-h w1:p1 ({held}; {unread})");
            assert_eq!((out, code), (line, 0));
            assert!(lead.herdr.prompts().is_empty());
            assert!(began.elapsed() < req.settle_timeout);
        }
    }

    #[test]
    fn a_claude_the_leads_own_claude_started_is_not_taken_for_a_second_one() {
        let mut lead = unclaimed_lead(Some(BARE), Some(ENDED));
        lead.procs.add(31, CLAUDE, 30, 310);
        lead.procs.set_cmdline(31, &[CLAUDE, "mcp", "serve"]);
        lead.herdr.set_foreground_pids("w1:p1", &[31, 30]);

        let (out, code) = lead.revive(&impatient(&lead));

        assert!(out.contains(&outside()), "{out}");
        assert_eq!(code, 1);
        assert!(lead.herdr.prompts().is_empty());
    }

    const ASKS: &str = "blocked: its pane waits on a question of Claude's, so not prompted: \
        answer it in pane w1:p1, then run loopherd revive --name lead-h";

    #[test]
    fn a_lead_that_reaches_a_question_as_it_is_prompted_says_where_to_answer() {
        let args = sandboxed_args("lead-h");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut lead = live_lead(Some(&args));
        lead.herdr.dialog_before_prompt = true;

        let (out, code) = lead.revive(&startup(lead.state.path()));

        let line = format!("alive lead-h w1:p1 ({ASKS})");
        assert_eq!((out.as_str(), code), (line.as_str(), 0));
        assert!(lead.herdr.prompts().is_empty());
        assert_eq!(lead.notes(), [format!("herdr's startup revive: {line}")]);
    }

    #[test]
    fn a_lead_that_reaches_a_question_while_revive_waits_for_its_claim_ends_the_wait() {
        /// Shows lead-h's question once revive, having listed the agents, reads the ledger again.
        struct Asks<'a>(MemLedger, &'a FakeHerdr, std::cell::Cell<u32>);
        impl Ledger for Asks<'_> {
            fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
                self.2.set(self.2.get() + 1);
                if self.2.get() == 3 {
                    self.1.set_status("lead-h", AgentStatus::Blocked);
                }
                self.0.entries()
            }
            fn record(&mut self, record: AgentRecord) -> Result<()> {
                self.0.record(record)
            }
            fn update(
                &mut self,
                name: &str,
                change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
            ) -> Result<AgentRecord> {
                self.0.update(name, change)
            }
            fn remove_herd(
                &mut self,
                herd: &str,
                before: &mut dyn FnMut(&[String]) -> Result<()>,
            ) -> Result<crate::ledger::RemovedHerd> {
                self.0.remove_herd(herd, before)
            }
            fn started(
                &mut self,
                mailboxes: &dyn Mailboxes,
                name: &str,
                at: SystemTime,
                resumed: bool,
            ) -> Result<Option<String>> {
                self.0.started(mailboxes, name, at, resumed)
            }
        }
        for handoff_waits in [false, true] {
            let mut lead = live_lead(Some(BARE));
            lead.ledger.0.get_mut("lead-h").unwrap().process = Some(ENDED);
            let req = ReviveRequest {
                settle_timeout: Duration::from_secs(10),
                ..startup(lead.state.path())
            };
            if handoff_waits {
                hand_off(&req, "lead-h", None);
            }
            let mut ledger = Asks(lead.ledger, &lead.herdr, Default::default());

            let (out, code) = revive(&lead.herdr, &lead.procs, &mut ledger, &req, &|s| {
                s.to_string()
            })
            .unwrap()
            .report();

            let line = format!(
                "alive lead-h w1:p1 ({ASKS}; its sandbox couldn't be checked: its claimed \
                 Claude, pid 30, has ended, and none is in pane w1:p1's foreground)"
            );
            assert_eq!((out, code), (line, 0));
            assert!(lead.herdr.prompts().is_empty());
        }
    }

    #[test]
    fn a_startup_revive_notes_a_bare_lead_whose_own_watch_runs() {
        let mut lead = live_lead(Some(BARE));
        let _watch = hold_watch(lead.state.path(), "lead-h");

        let (out, code) = lead.revive(&startup(lead.state.path()));

        let line = format!("alive lead-h w1:p1 ({}; watch running)", outside());
        assert_eq!((out.as_str(), code), (line.as_str(), 1));
        assert_eq!(lead.notes(), [format!("herdr's startup revive: {line}")]);
    }

    #[test]
    fn a_bare_lead_at_a_question_is_reported_outside_its_sandbox_and_where_to_answer() {
        let mut lead = live_lead(Some(BARE));
        lead.herdr.set_status("lead-h", AgentStatus::Blocked);

        let (out, code) = lead.revive(&lead.by_hand());

        let line = format!(
            "alive lead-h w1:p1 ({}; blocked: its pane waits on a question of Claude's, so not \
             prompted: answer it in pane w1:p1, then run loopherd revive --name lead-h)",
            outside()
        );
        assert_eq!((out, code), (line, 1));
        assert!(lead.herdr.prompts().is_empty());
    }

    #[test]
    fn a_bare_lead_its_herd_lets_run_unsandboxed_is_reported_and_still_prompted() {
        let mut lead = live_lead(Some(BARE));
        let req = lead.by_hand();
        set_lead_switch("sandbox = \"prefer\"");

        let (out, code) = lead.revive(&req);

        let line = format!(
            "alive lead-h w1:p1 ({}; prompted to re-arm its watch)",
            outside()
        );
        assert_eq!((out, code), (line, 0));
        assert_eq!(lead.herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn on_native_windows_a_live_lead_is_prompted_only_where_its_herd_can_run_one() {
        for (switch, prompted) in [("sandbox = \"prefer\"", true), ("", false)] {
            let mut lead = live_lead(Some(BARE));
            let mut req = lead.by_hand();
            req.paths.native_windows = true;
            set_lead_switch(switch);

            let (out, code) = lead.revive(&req);

            let says = match prompted {
                true => "running without its settings",
                false => "Claude Code has no sandbox on native Windows",
            };
            assert!(out.contains(says), "{out}");
            assert_eq!(code, i32::from(!prompted), "{out}");
            assert_eq!(!lead.herdr.prompts().is_empty(), prompted, "{out}");
        }
    }

    #[test]
    fn an_alive_lead_with_no_watch_running_is_prompted_to_re_arm() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_re_arm_prompt_left_unsubmitted_is_pressed_again_then_fails_naming_its_pane() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.swallow_enters(4);
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p4 (re-arm failed: lead-h's prompt is still unsubmitted in its \
                 input box after 3 more Enters: press Enter in pane w1:p4; \
                 run loopherd revive --name lead-h)",
                1
            )
        );
        assert_eq!(herdr.submits().len(), 3);
    }

    #[test]
    fn a_re_arm_prompt_whose_enter_is_swallowed_is_submitted_by_another() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.swallow_enters(1);
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(herdr.submits(), vec!["lead-h".to_string()]);
    }

    #[test]
    fn a_lead_done_before_its_re_arm_doesnt_take_its_done_for_a_prompt_left_in_its_box() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.set_status("lead-h", AgentStatus::Done);
        herdr.swallow_enters(1);
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(herdr.submits(), vec!["lead-h".to_string()]);
    }

    #[test]
    fn a_re_arm_prompt_that_opens_a_dialog_gets_no_enter() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.set_idle_on_prompt();
        herdr.set_screen_on_prompt("w1:p4", "Do you trust this folder?\n❯ 1. Yes\n  2. No\n");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p4 (re-arm failed: lead-h's prompt isn't confirmed submitted, \
                 and its input box doesn't show the prompt to press Enter on: check pane w1:p4; \
                 run loopherd revive --name lead-h)",
                1
            )
        );
        assert!(herdr.submits().is_empty());
    }

    const SKIPPED_REARM: &str = " (not prompted to re-arm: its pane shows a subagent's view; \
        switch it back to the main conversation, then run loopherd revive --name lead-h)";

    #[test]
    fn an_alive_lead_whose_pane_shows_a_subagent_view_is_not_prompted() {
        for screen in [SUBAGENT_PROMPT, SUBAGENT_PICKER] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
            herdr.set_screen("w1:p4", screen);
            let mut ledger = ledger([lead("lead-h", cwd.path())]);
            let (out, code) = run(&herdr, &mut ledger, &request());
            assert_eq!(out, format!("alive lead-h w1:p4{SKIPPED_REARM}"));
            assert_eq!(code, 1);
            assert!(herdr.prompts().is_empty());
        }
    }

    #[test]
    fn a_lead_whose_session_runs_in_the_background_fails_at_once_naming_it() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            backgrounded: |s, _| (s == "sess-lead-h").then(|| "9dcf060f".into()),
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            out,
            "failed lead-h: start: session sess-lead-h is running in the background \
             as 9dcf060f; stop it with claude stop 9dcf060f (or claude attach 9dcf060f \
             and quit it), then run loopherd revive --name lead-h"
        );
        assert_eq!(code, 1);
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().iter().all(|t| t.label != "lead-h"));
    }

    #[test]
    fn revive_asks_what_runs_in_the_background_from_the_members_repo() {
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            backgrounded: |_, repo| Some(format!("asked-from:{}", repo.display())),
            ..request()
        };

        let (out, _) = run(&herdr(), &mut ledger, &req);

        let asked = format!("asked-from:{}", cwd.path().display());
        assert!(out.contains(&asked), "{out}");
    }

    #[test]
    fn an_entry_whose_session_continued_into_a_background_one_fails_naming_that_one() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([stub("a", cwd.path())]);
        let req = ReviveRequest {
            backgrounded: |s, _| (s == "live").then(|| "9dcf060f".into()),
            ..request()
        };
        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &continued)
            .unwrap()
            .report();
        assert_eq!(
            out,
            "failed a: start: session live is running in the background as 9dcf060f; \
             stop it with claude stop 9dcf060f (or claude attach 9dcf060f and quit it), \
             then run loopherd revive --name a"
        );
        assert_eq!(code, 1);
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_started_lead_whose_pane_shows_a_subagent_view_is_not_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        herdr.set_screen("w1:p1", SUBAGENT_PICKER);
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, format!("resumed lead-h w1:p1{SKIPPED_REARM}"));
        assert_eq!(code, 1);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn dry_run_reports_the_skip_for_a_lead_whose_pane_shows_a_subagent_view() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.set_screen("w1:p4", SUBAGENT_PROMPT);
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            dry_run: true,
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(out, format!("alive lead-h w1:p4{SKIPPED_REARM}"));
        assert_eq!(code, 1, "the real run would exit 1");
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn dry_run_says_it_could_not_check_a_lead_whose_pane_it_cannot_read() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.fail_visible_text = true;
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            dry_run: true,
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p4 (can't tell whether it would be prompted: read lead-h's pane \
                 w1:p4 to check for a subagent view: pane read refused)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_watch_is_running_is_left_alone() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let _watch = hold_watch(state.path(), "lead-h");
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (watch running)", 0)
        );
        assert!(herdr.prompts().is_empty());
    }

    thread_local! {
        static WATCHES: std::cell::RefCell<Vec<(u32, PathBuf, crate::lock::Lock)>> =
            const { std::cell::RefCell::new(vec![]) };
        static TERMINATED: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(vec![]) };
    }

    /// Holds `lead`'s watch lock as watch `pid`, started at 400 as
    /// [`lead_pane_with`] starts it, would, until [`terminate_watch`] ends it.
    fn run_watch(dir: &Path, lead: &str, pid: u32) {
        hold_as(crate::watch::lead_lock_path(dir, lead), pid, 400);
    }

    fn hold_as(path: PathBuf, pid: u32, start: u64) {
        std::fs::write(&path, format!("{pid} {start}\n")).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let lock = crate::lock::Lock::try_take(file).unwrap().unwrap();
        WATCHES.with_borrow_mut(|w| w.push((pid, path, lock)));
    }

    fn terminate_watch(pid: u32) -> Result<()> {
        TERMINATED.with_borrow_mut(|t| t.push(pid));
        WATCHES.with_borrow_mut(|w| w.retain(|(held, ..)| *held != pid));
        Ok(())
    }

    fn terminated() -> Vec<u32> {
        TERMINATED.with_borrow(Clone::clone)
    }

    /// herdr server 10 → lead-h's pane shell 20 → its Claude 30, and process
    /// `pid` under `parent` running `argv` and holding lead-h's lock in `state`.
    fn lead_pane_with(pid: u32, parent: u32, argv: &[&str]) -> FakeProcs {
        let mut procs = FakeProcs::pane();
        procs.add(pid, "/home/u/.local/bin/loopherd", parent, 400);
        procs.set_cmdline(pid, argv);
        procs
    }

    /// lead-h, claimed by the Claude `pid` of `procs`, running with its settings.
    fn claimed_by(procs: &mut FakeProcs, pid: u32, cwd: &Path) -> AgentRecord {
        let args = sandboxed_args("lead-h");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        procs.set_cmdline(pid, &args);
        let mut record = lead("lead-h", cwd);
        let start = procs.start(pid).expect("a fake process");
        record.process = Some(Process { pid, start });
        record
    }

    /// lead-h alive in pane w1:p1, whose shell is `shell`.
    fn lead_herdr(shell: Option<u32>) -> FakeHerdr {
        let herdr = herdr();
        let pane = herdr.add_tab("w1", "lead-h", Path::new("/tmp"), false);
        herdr.set_shell_pid(&pane, shell);
        herdr.with_live_agent(Some("lead-h"), Some("sess-lead-h"), &pane)
    }

    fn revive_lead(herdr: &FakeHerdr, procs: &dyn Procs, state: &Path) -> (String, i32) {
        let cwd = tempfile::tempdir().unwrap();
        revive_record(herdr, procs, state, lead("lead-h", cwd.path()))
    }

    fn revive_record(
        herdr: &FakeHerdr,
        procs: &dyn Procs,
        state: &Path,
        record: AgentRecord,
    ) -> (String, i32) {
        let mut ledger = ledger([record]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state)),
            watch_locks: WatchLocks::in_dir(state),
            ..request()
        };
        revive(herdr, procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report()
    }

    #[test]
    fn a_watch_its_lead_s_claude_outlived_is_ended_and_the_lead_re_armed() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch", "h"]);
        let (out, code) = revive_lead(&herdr, &procs, state.path());
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; prompted to re-arm its watch)",
                0
            )
        );
        assert_eq!(terminated(), [4242]);
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    /// lead-h not alive in herdr, its worktree's shell pane, whose shell is 20, ready to reuse.
    fn dead_lead_herdr() -> FakeHerdr {
        let herdr = herdr();
        let worktree = worktree_path(&own_repo(), "lead-h");
        std::fs::create_dir_all(&worktree).unwrap();
        let pane = herdr.add_tab("w1", "lead-h", &worktree, true);
        herdr.set_shell_pid(&pane, Some(20));
        herdr
    }

    #[test]
    fn a_stale_watch_is_ended_after_revive_resumes_its_dead_lead() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = dead_lead_herdr();
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let (out, code) = revive_lead(&herdr, &procs, state.path());
        assert_eq!(
            (out.as_str(), code),
            (
                "resumed lead-h w1:p1 (ended stale watch pid 4242; prompted to re-arm its watch)",
                0
            )
        );
        assert_eq!(terminated(), [4242]);
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_dry_run_says_it_would_end_the_stale_watch_of_a_lead_it_would_resume() {
        for herdr in [dead_lead_herdr(), herdr()] {
            let state = tempfile::tempdir().unwrap();
            run_watch(state.path(), "lead-h", 4242);
            let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
            let cwd = tempfile::tempdir().unwrap();
            let mut ledger = ledger([lead("lead-h", cwd.path())]);
            let req = ReviveRequest {
                mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
                watch_locks: WatchLocks::in_dir(state.path()),
                dry_run: true,
                ..request()
            };
            let (out, _) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
                .unwrap()
                .report();
            assert!(
                out.ends_with(&format!(
                    "(would end stale watch pid 4242; would prompt: {REARM_PROMPT})"
                )),
                "{out}"
            );
            assert!(out.starts_with("would resume lead-h in "), "{out}");
            assert!(terminated().is_empty());
        }
    }

    /// Ends watch `pid` as [`terminate_watch`] does, and a fresh watch, pid
    /// 5000 started at 500, takes its lock at once.
    fn terminate_and_rewatch(pid: u32) -> Result<()> {
        let path =
            WATCHES.with_borrow(|w| w.iter().find(|(held, ..)| *held == pid).unwrap().1.clone());
        terminate_watch(pid)?;
        hold_as(path, 5000, 500);
        Ok(())
    }

    /// Ends watch `pid` while its lock stays held a moment longer, as an
    /// exiting process's does.
    fn terminate_slowly(pid: u32) -> Result<()> {
        TERMINATED.with_borrow_mut(|t| t.push(pid));
        let (_, _, lock) = WATCHES.with_borrow_mut(|w| {
            let at = w.iter().position(|(held, ..)| *held == pid).unwrap();
            w.remove(at)
        });
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(lock);
        });
        Ok(())
    }

    #[test]
    fn a_stale_watch_still_holding_its_lock_unlisted_is_waited_out_then_re_armed() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_slowly,
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; prompted to re-arm its watch)",
                0
            )
        );
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_stale_watch_s_lock_is_free_when_its_lead_is_prompted() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let mut herdr = lead_herdr(Some(20));
        let locks = WatchLocks::in_dir(state.path());
        herdr.on_prompt = Some(Box::new(move |_| {
            assert!(!locks.running("lead-h").unwrap());
        }));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_slowly,
            ..request()
        };
        revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string()).unwrap();
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_fresh_watch_taking_the_lock_from_an_ended_stale_one_is_success() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/home/u/.local/bin/loopherd", 30, 500);
        procs.set_cmdline(5000, &["loopherd", "watch", "h"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; watch running)",
                0
            )
        );
        assert_eq!(terminated(), [4242]);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lock_taken_from_an_ended_stale_watch_by_a_non_watch_fails_unprompted() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/usr/bin/vim", 1, 500);
        procs.set_cmdline(5000, &["vim"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; not prompted to re-arm: \
                 its watch lock names pid 5000, which isn't a loopherd watch, so revive left it alone)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lock_taken_from_an_ended_stale_watch_by_another_stale_watch_fails_unprompted() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/home/u/.local/bin/loopherd", 1, 500);
        procs.set_cmdline(5000, &["loopherd", "watch", "h"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; re-arm failed: \
                 its watch lock passed to stale watch pid 5000; run loopherd revive --name lead-h)",
                1
            )
        );
        assert_eq!(terminated(), [4242]);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_shell_read_error_judging_the_lock_after_a_stale_end_fails_unprompted() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let mut herdr = lead_herdr(Some(20));
        // Once each to see the pane started, to place its Claude and to judge the stale watch.
        herdr.fail_shell_pid_of = Some(("w1:p1".into(), 3));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/usr/bin/vim", 1, 500);
        procs.set_cmdline(5000, &["vim"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; re-arm failed: \
                 can't judge who took its watch lock: can't read pane w1:p1's shell: \
                 herdr pane process-info failed; run loopherd revive --name lead-h)",
                1
            )
        );
        assert!(req.watch_locks.running("lead-h").unwrap());
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_dry_run_where_revive_would_refuse_to_signal_says_so() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            dry_run: true,
            signalable: || bail!("refusing to signal: /proc/self is pid 7"),
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (re-arm would fail: can't end stale watch pid 4242: \
                 refusing to signal: /proc/self is pid 7)",
                1
            )
        );
        assert!(terminated().is_empty());
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_dry_run_says_it_would_end_a_stale_watch_and_signals_nothing() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            dry_run: true,
            ..request()
        };
        let (out, _) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            out,
            format!(
                "alive lead-h w1:p1 (would end stale watch pid 4242; would prompt: {REARM_PROMPT})"
            )
        );
        assert!(terminated().is_empty());
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_watch_under_the_lead_s_live_claude_is_left_alone() {
        // herdr may give the Claude itself as the pane's process, and a Claude
        // loopherd doesn't recognise as one still runs in the pane.
        for (shell, claude) in [(20, CLAUDE), (30, CLAUDE), (20, "/usr/bin/bun")] {
            let state = tempfile::tempdir().unwrap();
            run_watch(state.path(), "lead-h", 4242);
            let herdr = lead_herdr(Some(shell));
            let mut procs = lead_pane_with(4242, 41, &["loopherd", "watch"]);
            procs.add(30, claude, 20, 300);
            procs.add(41, "/bin/bash", 30, 350);
            let cwd = tempfile::tempdir().unwrap();
            let record = claimed_by(&mut procs, 30, cwd.path());
            let (out, code) = revive_record(&herdr, &procs, state.path(), record);
            assert_eq!(
                (out.as_str(), code),
                ("alive lead-h w1:p1 (watch running)", 0)
            );
            assert!(terminated().is_empty());
            assert!(herdr.prompts().is_empty());
        }
    }

    #[test]
    fn a_watch_recorded_with_another_start_than_its_pid_s_is_left_alone() {
        let state = tempfile::tempdir().unwrap();
        // A sandboxed watch records its pid from its own namespace, where the
        // host's process with that pid started at another time.
        hold_as(
            crate::watch::lead_lock_path(state.path(), "lead-h"),
            4242,
            999,
        );
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let (out, code) = revive_lead(&herdr, &procs, state.path());
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (watch running)", 0)
        );
        assert!(terminated().is_empty());
    }

    #[test]
    fn a_watch_recorded_without_its_start_is_left_alone() {
        let state = tempfile::tempdir().unwrap();
        let lock = crate::watch::lead_lock_path(state.path(), "lead-h");
        std::fs::write(&lock, "4242\n").unwrap();
        let _held = crate::lock::Lock::try_take(std::fs::File::open(&lock).unwrap())
            .unwrap()
            .unwrap();
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let (out, code) = revive_lead(&herdr, &procs, state.path());
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (watch running)", 0)
        );
        assert!(terminated().is_empty());
    }

    #[test]
    fn a_stale_watch_revive_cant_end_leaves_the_lead_unprompted_and_fails() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: |_| bail!("Operation not permitted"),
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (re-arm failed: can't end stale watch pid 4242: \
                 Operation not permitted; run loopherd revive --name lead-h)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lock_holder_that_is_not_a_loopherd_watch_is_left_alone() {
        for argv in [&["sleep", "600"][..], &["loopherd", "status"]] {
            let state = tempfile::tempdir().unwrap();
            run_watch(state.path(), "lead-h", 4242);
            let herdr = lead_herdr(Some(20));
            let procs = lead_pane_with(4242, 1, argv);
            let (out, code) = revive_lead(&herdr, &procs, state.path());
            assert_eq!(
                (out.as_str(), code),
                (
                    "alive lead-h w1:p1 (not prompted to re-arm: its watch lock names pid 4242, \
                     which isn't a loopherd watch, so revive left it alone)",
                    1
                )
            );
            assert!(terminated().is_empty());
            assert!(herdr.prompts().is_empty());
        }
    }

    /// Revives lead-h with `req`, its handoff waiting, its mailbox and watch lock in `state`.
    fn revive_waiting_lead(
        herdr: &FakeHerdr,
        procs: &dyn Procs,
        state: &Path,
        req: ReviveRequest,
    ) -> (String, i32) {
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state)),
            watch_locks: WatchLocks::in_dir(state),
            ..req
        };
        hand_off(&req, "lead-h", None);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        revive(herdr, procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report()
    }

    #[test]
    fn a_waiting_lead_whose_lock_another_process_holds_fails_and_is_named_for_a_restart() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["sleep", "600"]);
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), request());
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (not prompted to re-arm: its watch lock names pid 4242, \
                 which isn't a loopherd watch, so revive left it alone; lead-h handed off, \
                 so not prompted: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_with_a_self_restart_waiting_still_fails_on_a_lock_another_process_holds() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["sleep", "600"]);
        let req = request();
        let _waiter = restart::take(&req.paths.state, "lead-h", "waiter")
            .unwrap()
            .unwrap();
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (not prompted to re-arm: its watch lock names pid 4242, \
                 which isn't a loopherd watch, so revive left it alone; lead-h handed off, \
                 so not prompted: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_stale_watch_revive_cant_end_fails_and_is_named_for_a_restart() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let req = ReviveRequest {
            terminate: |_| bail!("Operation not permitted"),
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (re-arm failed: can't end stale watch pid 4242: \
                 Operation not permitted; run loopherd revive --name lead-h; lead-h handed off, \
                 so not prompted: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_dry_run_on_a_waiting_lead_whose_stale_watch_it_couldnt_end_fails() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let req = ReviveRequest {
            dry_run: true,
            signalable: || bail!("refusing to signal: /proc/self is pid 7"),
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (re-arm would fail: can't end stale watch pid 4242: \
                 refusing to signal: /proc/self is pid 7; lead-h handed off, \
                 so would not prompt: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert!(terminated().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_lock_passed_to_another_stale_watch_fails() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/home/u/.local/bin/loopherd", 1, 500);
        procs.set_cmdline(5000, &["loopherd", "watch", "h"]);
        let req = ReviveRequest {
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; re-arm failed: \
                 its watch lock passed to stale watch pid 5000; run loopherd revive --name lead-h; \
                 lead-h handed off, so not prompted: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_stale_watch_is_ended_is_named_for_a_restart() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let req = ReviveRequest {
            terminate: terminate_watch,
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; lead-h handed off, \
                 so not prompted: loopherd restart lead-h once its herd resumes)",
                0
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_watch_lock_cant_be_read_fails_and_is_named_for_a_restart() {
        let state = tempfile::tempdir().unwrap();
        let not_a_dir = state.path().join("locks");
        fs::write(&not_a_dir, "").unwrap();
        let herdr = lead_herdr(Some(20));
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(&not_a_dir),
            ..request()
        };
        hand_off(&req, "lead-h", None);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = revive(&herdr, &FakeProcs::pane(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();
        assert_eq!(
            (out.as_str(), code),
            (
                format!(
                    "alive lead-h w1:p1 (re-arm failed: open {}: Not a directory (os error 20); \
                     run loopherd revive --name lead-h; lead-h handed off, \
                     so not prompted: loopherd restart lead-h once its herd resumes)",
                    not_a_dir.join("watch-lead-h.lock").display()
                )
                .as_str(),
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_lock_a_non_watch_takes_from_its_ended_stale_watch_fails() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/usr/bin/vim", 1, 500);
        procs.set_cmdline(5000, &["vim"]);
        let req = ReviveRequest {
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; not prompted to re-arm: \
                 its watch lock names pid 5000, which isn't a loopherd watch, so revive left it alone; \
                 lead-h handed off, so not prompted: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert_eq!(terminated(), [4242]);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_lock_revive_cant_judge_after_ending_its_stale_watch_fails() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let mut herdr = lead_herdr(Some(20));
        // Once each to see the pane started, to place its Claude and to judge the stale watch.
        herdr.fail_shell_pid_of = Some(("w1:p1".into(), 3));
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/usr/bin/vim", 1, 500);
        procs.set_cmdline(5000, &["vim"]);
        let req = ReviveRequest {
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; re-arm failed: \
                 can't judge who took its watch lock: can't read pane w1:p1's shell: \
                 herdr pane process-info failed; run loopherd revive --name lead-h; \
                 lead-h handed off, so not prompted: loopherd restart lead-h once its herd resumes)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_waiting_lead_whose_pane_herdr_hasnt_started_judges_its_locks_new_holder_as_in_a_new_tab() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        herdr.resume_pending("w1:p1", None, 0);
        let mut procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        procs.add(5000, "/home/u/.local/bin/loopherd", 20, 500);
        procs.set_cmdline(5000, &["loopherd", "watch", "h"]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(50),
            terminate: terminate_and_rewatch,
            ..request()
        };
        let (out, code) = revive_waiting_lead(&herdr, &procs, state.path(), req);
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; re-arm failed: \
                 its watch lock passed to stale watch pid 5000; run loopherd revive --name lead-h; \
                 lead-h handed off, so not prompted: loopherd restart lead-h once its herd resumes; \
                 its sandbox couldn't be checked: herdr hasn't started pane w1:p1 to resume its \
                 Claude after 50ms; it does once a client attaches)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_pane_closes_after_herdr_started_it_has_its_watch_judged_as_in_a_new_tab() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let mut herdr = lead_herdr(Some(20));
        herdr.close_after_shell_pid_reads = Some(("w1:p1".into(), 1));
        let procs = lead_pane_with(4242, 20, &["loopherd", "watch"]);
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            terminate: terminate_watch,
            ..request()
        };
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (ended stale watch pid 4242; re-arm failed: \
                 agent lead-h not found; run loopherd revive --name lead-h)",
                1
            )
        );
        assert_eq!(terminated(), [4242]);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_watch_runs_is_not_warned_of_a_mailbox_that_cant_say_whether_its_handoff_waits()
    {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 20, &["loopherd", "watch"]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            ..request()
        };
        hand_off(&req, "lead-h", None);
        fs::create_dir(state.path().join("lead-h.jsonl")).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (watch running)", 0)
        );
    }

    #[test]
    fn a_lead_without_a_watch_is_warned_of_a_mailbox_that_cant_say_whether_its_handoff_waits() {
        let state = tempfile::tempdir().unwrap();
        let herdr = lead_herdr(Some(20));
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            ..request()
        };
        hand_off(&req, "lead-h", None);
        let flat = state.path().join("lead-h.jsonl");
        fs::create_dir(&flat).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = revive(&herdr, &FakeProcs::pane(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();
        assert_eq!(
            (out.as_str(), code),
            (
                format!(
                    "warning lead-h: can't tell whether its handoff is waiting: \
                     could not read {}: isn't a plain file\n\
                     alive lead-h w1:p1 (prompted to re-arm its watch)",
                    flat.display()
                )
                .as_str(),
                0
            )
        );
    }

    #[test]
    fn a_lead_whose_pane_herdr_hasnt_started_is_warned_of_a_mailbox_that_cant_say_whether_its_handoff_waits()
     {
        let state = tempfile::tempdir().unwrap();
        let herdr = lead_herdr(Some(20));
        herdr.resume_pending("w1:p1", None, 0);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            settle_timeout: Duration::from_millis(50),
            ..request()
        };
        hand_off(&req, "lead-h", None);
        let flat = state.path().join("lead-h.jsonl");
        fs::create_dir(&flat).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = revive(&herdr, &FakeProcs::pane(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();
        assert_eq!(
            (out.as_str(), code),
            (
                format!(
                    "warning lead-h: can't tell whether its handoff is waiting: \
                     could not read {}: isn't a plain file\n\
                     alive lead-h w1:p1 (re-arm failed: herdr hasn't started pane w1:p1 \
                     to resume its Claude after 50ms; it does once a client attaches; \
                     run loopherd revive --name lead-h)",
                    flat.display()
                )
                .as_str(),
                1
            )
        );
    }

    #[test]
    fn a_lock_held_only_by_a_read_only_probe_is_not_a_watch_to_end() {
        let state = tempfile::tempdir().unwrap();
        let lock = crate::watch::lead_lock_path(state.path(), "lead-h");
        crate::lock::open(&lock).unwrap();
        let _probe = crate::lock::Lock::try_take(std::fs::File::open(&lock).unwrap())
            .unwrap()
            .unwrap();
        let herdr = lead_herdr(Some(20));
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let (out, code) = revive_lead(&herdr, &procs, state.path());
        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (watch running)", 0)
        );
        assert!(terminated().is_empty());
    }

    #[test]
    fn a_stale_watch_ended_at_a_live_handoff_still_gets_its_lead_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = alive_lead_herdr();
        let mut procs = shell_under(&herdr, 1, 150);
        herdr.set_shell_pid("w1:p1", Some(25));
        procs.add(25, "/bin/bash", 1, 150);
        procs.add(4242, "/home/u/.local/bin/loopherd", 1, 400);
        procs.set_cmdline(4242, &["loopherd", "watch"]);
        procs.add(26, CLAUDE, 25, 160);
        let record = claimed_by(&mut procs, 26, cwd.path());

        let out = run_startup(&herdr, &procs, record, state.path());

        assert_eq!(
            out,
            "alive lead-h w1:p1 (ended stale watch pid 4242; prompted to re-arm its watch)"
        );
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_held_lock_whose_holder_cant_be_traced_is_left_alone() {
        let state = tempfile::tempdir().unwrap();
        run_watch(state.path(), "lead-h", 4242);
        let herdr = lead_herdr(None);
        let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
        let (out, _) = revive_lead(&herdr, &procs, state.path());
        assert_eq!(out, "alive lead-h w1:p1 (watch running)");
        assert!(terminated().is_empty());
    }

    #[test]
    fn a_free_lock_left_by_an_ended_watch_still_gets_a_prompt() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        drop(hold_watch(state.path(), "lead-h"));
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            ..request()
        };
        run(&herdr, &mut ledger, &req);
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_revive_starts_is_prompted_to_re_arm() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            ("resumed lead-h w1:p1 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_revived_lead_s_writable_state_dirs_exist_when_its_claude_starts() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        let state = req.paths.state_dir();
        let dirs = ["broker/lead-h/requests", "handoffs/lead-h"].map(|d| state.join(d));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let record = (seen.clone(), dirs.clone());
        herdr.on_start = Some(Box::new(move || {
            let (seen, dirs) = &record;
            *seen.lock().unwrap() = dirs.iter().map(|d| d.is_dir()).collect();
        }));

        run(&herdr, &mut ledger, &req);

        assert_eq!(*seen.lock().unwrap(), [true, true], "{dirs:?}");
    }

    #[test]
    fn a_revived_lead_resumes_in_its_sandbox_with_its_settings_written_afresh() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut lead = lead("lead-h", cwd.path());
        lead.claude_args = ["--model", "opus", "--settings", "/old/lead-h.json"]
            .map(String::from)
            .into();
        let mut ledger = ledger([lead]);
        let req = request();

        run(&herdr, &mut ledger, &req);

        let settings = req.paths.config_dir().join("sandbox/lead-h.json");
        assert_eq!(
            herdr.started()[0].args,
            [
                "--resume",
                "sess-lead-h",
                "--model",
                "opus",
                "--settings",
                &settings.display().to_string(),
                "--strict-mcp-config",
                "--mcp-config",
                &settings.with_extension("mcp.json").display().to_string(),
            ]
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(written["sandbox"]["failIfUnavailable"], true);
    }

    #[test]
    fn reviving_two_leads_probes_the_sandbox_once() {
        static PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-a", cwd.path()), lead("lead-b", cwd.path())]);
        let req = ReviveRequest {
            sandbox: |_| {
                PROBES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(crate::sandbox::Sockets::Blocked)
            },
            ..request()
        };

        run(&herdr, &mut ledger, &req);

        assert_eq!(herdr.started().len(), 2);
        assert_eq!(PROBES.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn reviving_leads_of_two_repos_probes_the_sandbox_from_each() {
        let cwd = tempfile::tempdir().unwrap();
        let of_repo = |name: &str, repo: &str| AgentRecord {
            repo: repo.into(),
            ..lead(name, cwd.path())
        };
        let mut ledger = ledger([of_repo("lead-a", "/src/a"), of_repo("lead-b", "/src/b")]);
        let req = ReviveRequest {
            sandbox: |repo| {
                Err(Unavailable {
                    why: format!("seen from {}", repo.display()),
                    fix: "none".into(),
                })
            },
            ..request()
        };

        let (out, _) = run(&herdr(), &mut ledger, &req);

        assert!(out.contains("seen from /src/a"), "{out}");
        assert!(out.contains("seen from /src/b"), "{out}");
    }

    #[test]
    fn a_lead_revived_into_its_sandbox_is_recorded_as_running_in_it() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut lead = lead("lead-h", cwd.path());
        lead.claude_args = vec!["--model".into(), "opus".into()];
        let mut ledger = ledger([lead]);
        let req = request();

        run(&herdr, &mut ledger, &req);

        let revived = &ledger.0["lead-h"];
        assert_eq!(revived.claude_args, herdr.started()[0].args[2..]);
        assert_eq!(
            crate::doctor::lead_sandbox_check(&req.paths, revived).map(|c| c.detail),
            None
        );
        assert_eq!(
            sandbox::check_running(&req.paths, &crate::process::FakeProcs::pane(), revived, "h")
                .unwrap(),
            sandbox::Running::Sandboxed(vec![])
        );
    }

    #[test]
    fn a_lead_resumes_as_loopherd_kept_it_whatever_its_ledger_entry_now_says() {
        let herdr = herdr();
        let req = request();
        let kept = sandbox::Lead {
            herd: "h".into(),
            args: vec!["--model".into(), "opus".into()],
            path: None,
        };
        sandbox::prepare(&req.paths, "lead-h", &kept, || {
            Ok(crate::sandbox::Sockets::Blocked)
        })
        .unwrap();
        let worktree = worktree_path(&own_repo(), "lead-h");
        std::fs::create_dir_all(&worktree).unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut tampered = record("lead-h", home.path());
        tampered.herd = Some("other".into());
        tampered.claude_args = vec!["--add-dir".into(), "/".into()];
        let mut ledger = ledger([tampered]);

        run(&herdr, &mut ledger, &req);

        let settings = sandbox::settings_file(&req.paths, "lead-h");
        assert_eq!(
            herdr.started()[0].args,
            [
                "--resume",
                "sess-lead-h",
                "--model",
                "opus",
                "--settings",
                &settings.display().to_string(),
                "--strict-mcp-config",
                "--mcp-config",
                &settings.with_extension("mcp.json").display().to_string(),
            ]
        );
        assert_eq!(herdr.tabs()[0].cwd, worktree);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            written["sandbox"]["filesystem"]["allowWrite"][0],
            worktree.display().to_string()
        );
    }

    #[test]
    fn a_lead_loopherd_kept_no_record_of_resumes_only_when_named() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut unkept = unkept_lead("lead-h", cwd.path());
        unkept.claude_args = [
            "--model",
            "opus",
            "--settings",
            "/old/lead-h.json",
            "--strict-mcp-config",
            "--mcp-config",
            "/old/lead-h.mcp.json",
        ]
        .map(String::from)
        .into();
        let mut ledger = ledger([unkept]);

        let (out, code) = run(&herdr, &mut ledger, &request());

        assert_eq!(code, 1);
        assert_eq!(
            out,
            "failed lead-h: sandbox: lead-h is a lead loopherd kept no record of, so its \
             ledger entry alone says how to start it; if that entry is yours, run loopherd \
             revive --name lead-h"
        );
        assert!(herdr.started().is_empty());

        let named = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &named);

        assert_eq!(code, 0, "{out}");
        let settings = sandbox::settings_file(&named.paths, "lead-h");
        assert_eq!(
            herdr.started()[0].args,
            [
                "--resume",
                "sess-lead-h",
                "--model",
                "opus",
                "--settings",
                &settings.display().to_string(),
                "--strict-mcp-config",
                "--mcp-config",
                &settings.with_extension("mcp.json").display().to_string(),
            ]
        );
    }

    #[test]
    fn a_lead_whose_kept_record_is_corrupt_resumes_from_its_ledger_entry_when_named() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([unkept_lead("lead-h", cwd.path())]);
        let file = own_paths().config_dir().join("sandbox/lead-h.lead.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"herd\": \"h\", \"ar").unwrap();

        let (out, code) = run(&herdr, &mut ledger, &request());

        assert_eq!(code, 1);
        assert!(
            out.starts_with(&format!(
                "failed lead-h: sandbox: lead-h's kept record can't be read, so its ledger entry \
                 alone says how to start it; if that entry is yours, run loopherd revive --name \
                 lead-h: parse {}",
                file.display()
            )),
            "{out}"
        );
        assert!(herdr.started().is_empty());

        let named = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };
        let (out, code) = run(&herdr, &mut ledger, &named);

        assert_eq!(code, 0, "{out}");
        assert_eq!(herdr.started().len(), 1);
        let kept = sandbox::Lead::kept(&own_paths(), "lead-h")
            .unwrap()
            .unwrap();
        assert_eq!(kept.herd, "h");
        assert!(broker::restart_owed(&own_paths(), "lead-h"));
    }

    #[test]
    fn a_worker_under_a_lead_name_with_an_unreadable_lead_record_fails_even_when_named() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([AgentRecord {
            herd: Some("h".into()),
            ..record("lead-h", cwd.path())
        }]);
        std::fs::create_dir_all(worktree_path(&own_repo(), "lead-h")).unwrap();
        let file = own_paths().config_dir().join("sandbox/lead-h.lead.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"herd\": \"h\", \"ar").unwrap();
        let named = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &named);

        assert_eq!(code, 1, "{out}");
        assert!(
            out.starts_with(&format!(
                "failed lead-h: sandbox: lead-h is a worker under a lead's name whose kept \
                 lead-h.lead.json can't be read; loopherd doctor says how to fix it: parse {}",
                file.display()
            )),
            "{out}"
        );
        assert!(herdr.started().is_empty());
        assert!(sandbox::Lead::kept(&own_paths(), "lead-h").is_err());
        assert!(!broker::restart_owed(&own_paths(), "lead-h"));
    }

    #[test]
    fn a_role_from_another_version_with_an_unreadable_lead_record_is_not_called_a_worker() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([AgentRecord {
            role: Some(crate::ledger::Role::Unknown("overseer".into())),
            ..unkept_lead("lead-h", cwd.path())
        }]);
        let file = own_paths().config_dir().join("sandbox/lead-h.lead.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"herd\": \"h\", \"ar").unwrap();
        let named = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &named);

        assert_eq!(code, 1, "{out}");
        assert!(
            out.starts_with(&format!(
                "failed lead-h: sandbox: the ledger records lead-h with a role this loopherd \
                 doesn't know, and its kept lead-h.lead.json can't be read; loopherd doctor says \
                 how to fix it: parse {}",
                file.display()
            )),
            "{out}"
        );
        assert!(herdr.started().is_empty());
        assert!(sandbox::Lead::kept(&own_paths(), "lead-h").is_err());
    }

    #[test]
    fn a_running_lead_loopherd_kept_no_record_of_is_told_to_quit_before_revive_names_it() {
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([unkept_lead("lead-h", cwd.path())]);
        let running = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");

        let (out, code) = run(&running, &mut ledger, &request());

        assert_eq!(code, 1);
        assert_eq!(
            out,
            "failed lead-h: sandbox: lead-h is a lead loopherd kept no record of, so its \
             ledger entry alone says how to start it; if that entry is yours, quit its Claude, \
             then run loopherd revive --name lead-h"
        );
        assert!(running.started().is_empty());
    }

    #[test]
    fn a_running_lead_whose_kept_record_is_corrupt_is_told_to_quit_before_revive_names_it() {
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([unkept_lead("lead-h", cwd.path())]);
        let file = own_paths().config_dir().join("sandbox/lead-h.lead.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"herd\": \"h\", \"ar").unwrap();
        let running = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");

        let (out, code) = run(&running, &mut ledger, &request());

        assert_eq!(code, 1);
        assert!(
            out.starts_with(&format!(
                "failed lead-h: sandbox: lead-h's kept record can't be read, so its ledger entry \
                 alone says how to start it; if that entry is yours, quit its Claude, then run \
                 loopherd revive --name lead-h: parse {}",
                file.display()
            )),
            "{out}"
        );
        assert!(running.started().is_empty());

        let quit = herdr();
        let named = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };
        let (out, code) = run(&quit, &mut ledger, &named);

        assert_eq!(code, 0, "{out}");
        assert_eq!(quit.started().len(), 1);
        assert!(broker::lead_env(&own_paths(), "lead-h").is_ok());
    }

    #[test]
    fn a_lead_revived_on_prefer_without_its_sandbox_is_flagged_in_the_ledger() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request()
        };
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                own_repo()
            ),
        )
        .unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(!herdr.started()[0].args.contains(&"--settings".to_string()));
        let revived = &ledger.0["lead-h"];
        assert_eq!(revived.claude_args, herdr.started()[0].args[2..]);
        assert_eq!(
            crate::doctor::lead_sandbox_check(&req.paths, revived).map(|c| c.detail),
            Some(sandbox::hook_only_warning(
                "lead-h",
                "bubblewrap not installed"
            ))
        );
    }

    #[test]
    fn a_lead_adopted_from_its_unsandboxed_ledger_entry_isnt_given_its_launchs_denies_twice() {
        let cwd = tempfile::tempdir().unwrap();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            name: Some("lead-h".into()),
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request()
        };
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                own_repo()
            ),
        )
        .unwrap();
        let (out, code) = run(&herdr(), &mut ledger, &req);
        assert_eq!(code, 0, "{out}");
        // Its ledger entry now says how loopherd launched it, and nothing else does.
        std::fs::remove_file(sandbox::lead_file(&req.paths, "lead-h")).unwrap();

        let herdr = herdr();
        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("--disallowedTools"), "{out}");
        let args = &herdr.started()[0].args;
        let denies = args.iter().filter(|a| a.starts_with("--disallowedTools"));
        assert_eq!(denies.count(), 1, "{args:?}");
    }

    /// A revive on native Windows of herd `h` with `lead` as its `[lead]`,
    /// whose probe fails the test, since Windows has no sandbox to probe.
    fn windows_request(lead: &str) -> ReviveRequest {
        let req = ReviveRequest {
            paths: Paths {
                native_windows: true,
                ..own_paths()
            },
            sandbox: |_| panic!("the sandbox was probed"),
            ..request()
        };
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!("repo = {:?}\n[lead]\nprompt = \"go\"\n{lead}\n", own_repo()),
        )
        .unwrap();
        req
    }

    #[test]
    fn a_windows_lead_on_prefer_is_revived_hook_only_with_its_settings() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = windows_request("sandbox = \"prefer\"\nunix_sockets = \"all\"");

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let args = &herdr.started()[0].args;
        let settings = sandbox::settings_file(&req.paths, "lead-h");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--settings", &settings.display().to_string()]),
            "{args:?}"
        );
        let revived = &ledger.0["lead-h"];
        let why = "Claude Code has no sandbox on native Windows";
        assert_eq!(revived.unsandboxed.as_deref(), Some(why));
        assert_eq!(revived.sockets_unblocked, None);
    }

    #[test]
    fn a_windows_lead_under_require_fails_naming_wsl2_and_prefer() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);

        let (out, code) = run(&herdr, &mut ledger, &windows_request(""));

        assert_eq!(code, 1, "{out}");
        assert!(out.starts_with("failed lead-h"), "{out}");
        assert!(out.contains("WSL2"), "{out}");
        assert!(
            out.contains("loopherd herd set h lead.sandbox '\"prefer\"'"),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_windows_lead_with_install_on_fails_naming_the_source_install() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = windows_request("sandbox = \"prefer\"\ninstall = true");

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1, "{out}");
        assert!(out.starts_with("failed lead-h"), "{out}");
        assert!(
            out.contains("loopherd herd set h lead.install false"),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_windows_lead_whose_broker_restart_is_owed_has_its_broker_restarted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            broker: |_, _| panic!("a broker was started, not restarted"),
            restart_broker: |paths, lead, _| {
                std::fs::create_dir_all(paths.state_dir())?;
                Ok(std::fs::write(paths.state_dir().join("restarted"), lead)?)
            },
            ..windows_request("sandbox = \"prefer\"")
        };
        broker::testing::owe_restart(&req.paths, "lead-h");

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let restarted = req.paths.state_dir().join("restarted");
        assert_eq!(std::fs::read_to_string(restarted).unwrap(), "lead-h");
    }

    #[test]
    fn a_lead_revived_on_prefer_where_its_sandbox_cant_block_unix_sockets_is_flagged() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            sandbox: |_| {
                Ok(sandbox::Sockets::Open(Unavailable {
                    why: "Claude Code finds no seccomp filter".into(),
                    fix: "npm install -g @anthropic-ai/sandbox-runtime".into(),
                }))
            },
            ..request()
        };
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                own_repo()
            ),
        )
        .unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(herdr.started()[0].args.contains(&"--settings".to_string()));
        assert!(
            out.contains("lead-h's sandbox can't block Unix sockets"),
            "{out}"
        );
        let revived = &ledger.0["lead-h"];
        assert_eq!(revived.unsandboxed, None);
        assert_eq!(
            revived.sockets_unblocked.as_deref(),
            Some("Claude Code finds no seccomp filter")
        );
    }

    #[test]
    fn a_lead_whose_herd_turned_weaker_network_isolation_on_is_revived_with_it_and_a_warning() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nweaker_network_isolation = true\n",
                own_repo()
            ),
        )
        .unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains("lead-h's sandbox lets it reach macOS's certificate service"),
            "{out}"
        );
        let file = sandbox::settings_file(&req.paths, "lead-h");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(written["sandbox"]["enableWeakerNetworkIsolation"], true);
    }

    #[test]
    fn a_credentials_lead_with_every_unix_socket_open_is_not_revived_under_either_mode() {
        for mode in ["require", "prefer"] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr();
            let mut ledger = ledger([lead("lead-h", cwd.path())]);
            let req = request();
            std::fs::write(
                req.paths.herds_dir().join("h.toml"),
                format!(
                    "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                     sandbox = \"{mode}\"\nunix_sockets = \"all\"\n",
                    own_repo()
                ),
            )
            .unwrap();

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert_eq!(code, 1, "{mode}: {out}");
            assert!(
                out.starts_with(
                    "failed lead-h: sandbox: lead-h can't start with merge_guard = \
                     \"credentials\": unix_sockets = \"all\" opens your ssh agent"
                ),
                "{mode}: {out}"
            );
            assert!(herdr.started().is_empty(), "{mode}");
        }
    }

    #[test]
    fn a_credentials_lead_whose_workers_sandbox_isnt_required_is_not_revived_under_either_mode() {
        for (table, worker) in [
            ("[worker]\nsandbox = \"off\"\n", "off"),
            ("[worker]\nsandbox = \"prefer\"\n", "prefer"),
            ("", "off"),
        ] {
            for mode in ["require", "prefer"] {
                let (herdr, out, code) = revive_credentials_lead(mode, table);

                assert_eq!(code, 1, "{table:?} {mode}: {out}");
                assert!(
                    out.starts_with(&format!(
                        "failed lead-h: sandbox: lead-h can't start with merge_guard = \
                         \"credentials\": its workers must run sandboxed, or it could have one \
                         merge or force-push as you, and [worker] sandbox is \"{worker}\", not \
                         \"require\"; run loopherd herd set h worker.sandbox '\"require\"'"
                    )),
                    "{table:?} {mode}: {out}"
                );
                assert!(herdr.started().is_empty(), "{table:?} {mode}");
            }
        }
    }

    #[test]
    fn a_credentials_lead_whose_workers_sandbox_is_required_is_not_refused_for_its_workers() {
        for mode in ["require", "prefer"] {
            let (herdr, out, code) =
                revive_credentials_lead(mode, "[worker]\nsandbox = \"require\"\n");

            // Past the check on its workers, it stops at the deploy key this herd lacks.
            assert_eq!(code, 1, "{mode}: {out}");
            assert!(
                out.starts_with(
                    "failed lead-h: sandbox: lead-h can't start with merge_guard = \
                     \"credentials\": no deploy key at "
                ),
                "{mode}: {out}"
            );
            assert!(herdr.started().is_empty(), "{mode}");
        }
    }

    /// This machine's ledger of `lead`, as `laptop` joined to the authority on `desk.lan`.
    fn joined_ledger(lead: AgentRecord) -> crate::ledger::FileLedger {
        let root = own_reports_dir().join("loopherd");
        let authority = root.join("config/authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(
            authority.join("client.json"),
            r#"{"url": "https://desk.lan:7443", "device": "laptop", "token": "t"}"#,
        )
        .unwrap();
        let mut ledger = crate::ledger::FileLedger::beside(
            root.join("joined-state/ledger.json"),
            "laptop".into(),
            BTreeMap::new(),
        );
        ledger.record(lead).unwrap();
        ledger
    }

    /// Guards herd `h` by credentials, as after its lead started without the guard.
    fn guard_by_credentials(req: &ReviveRequest) {
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 [worker]\nsandbox = \"require\"\n",
                own_repo()
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_joined_lead_of_a_credentials_guarded_herd_is_refused_and_nothing_is_revived() {
        for dry_run in [false, true] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr();
            let mut ledger = joined_ledger(lead("lead-h-laptop", cwd.path()));
            let before = ledger.entries().unwrap();
            let req = ReviveRequest {
                dry_run,
                broker: |_, lead| panic!("started a broker for {lead}"),
                restart_broker: |_, lead, _| panic!("restarted {lead}'s broker"),
                ..request()
            };
            guard_by_credentials(&req);

            let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| s.into())
                .unwrap()
                .report();

            assert_eq!(
                out,
                "refused lead-h-laptop: a lead on laptop can't merge for a credentials-guarded \
                 herd (D114); its token stays on desk.lan"
            );
            assert_eq!(code, 1);
            assert!(herdr.started().is_empty());
            assert!(herdr.tabs().is_empty());
            assert_eq!(ledger.entries().unwrap(), before);
        }
    }

    #[test]
    fn a_running_joined_lead_of_a_credentials_guarded_herd_is_left_running() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr =
            herdr().with_live_agent(Some("lead-h-laptop"), Some("sess-lead-h-laptop"), "w1:p4");
        let mut ledger = joined_ledger(lead("lead-h-laptop", cwd.path()));
        let req = request();
        guard_by_credentials(&req);

        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| s.into())
            .unwrap()
            .report();

        assert!(out.starts_with("alive lead-h-laptop w1:p4"), "{out}");
        assert_eq!(code, 0, "{out}");
    }

    #[test]
    fn a_joined_lead_running_under_another_session_is_a_collision_and_keeps_its_broker() {
        for session in [Some("other"), None] {
            let cwd = tempfile::tempdir().unwrap();
            let herdr = herdr().with_live_agent(Some("lead-h-laptop"), session, "w1:p4");
            let mut ledger = joined_ledger(lead("lead-h-laptop", cwd.path()));
            let req = ReviveRequest {
                broker: |_, lead| anyhow::bail!("asked to start {lead}'s broker"),
                ..request()
            };
            guard_by_credentials(&req);

            let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| s.into())
                .unwrap()
                .report();

            assert_eq!(
                out,
                "warning lead-h-laptop: its broker didn't start: asked to start \
                 lead-h-laptop's broker\n\
                 collision lead-h-laptop: the name is held by pane w1:p4 under another session",
                "{session:?}"
            );
        }
    }

    #[test]
    fn the_herds_hosts_lead_of_a_credentials_guarded_herd_is_revived() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        guard_by_credentials(&req);
        let url = "https://github.com/acme/widgets.git";
        std::fs::create_dir_all(own_repo()).unwrap();
        crate::worktree::testing::git(&own_repo(), &["init", "-q"]).unwrap();
        crate::worktree::testing::git(&own_repo(), &["remote", "add", "origin", url]).unwrap();
        let credentials = req.paths.config_dir().join("credentials");
        std::fs::create_dir_all(&credentials).unwrap();
        std::fs::write(credentials.join("h.key"), "a private key\n").unwrap();
        std::fs::write(credentials.join("h.token"), "github_pat_1\n").unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert!(out.starts_with("resumed lead-h w1:p1"), "{out}");
        assert_eq!(code, 0, "{out}");
        assert_eq!(herdr.started()[0].args[..2], ["--resume", "sess-lead-h"]);
    }

    /// Revives a credentials lead under lead sandbox `mode`, its herd's
    /// `[worker]` written as `worker`.
    fn revive_credentials_lead(mode: &str, worker: &str) -> (FakeHerdr, String, i32) {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 sandbox = \"{mode}\"\n{worker}",
                own_repo()
            ),
        )
        .unwrap();
        let (out, code) = run(&herdr, &mut ledger, &req);
        (herdr, out, code)
    }

    #[test]
    fn a_revived_worker_keeps_its_own_settings() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut worker = record("w", cwd.path());
        worker.claude_args = ["--settings", "/herd/worker.json"].map(String::from).into();
        let mut ledger = ledger([worker]);

        run(&herdr, &mut ledger, &request());

        assert_eq!(
            herdr.started()[0].args,
            ["--resume", "sess-w", "--settings", "/herd/worker.json"]
        );
    }

    #[test]
    fn a_lead_whose_sandbox_cant_start_is_not_revived_under_require() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1);
        assert!(
            out.starts_with(
                "failed lead-h: sandbox: lead-h can't run sandboxed: its sandbox can't start: \
                 bubblewrap not installed;"
            ),
            "{out}"
        );
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_lead_whose_user_settings_loosen_its_sandbox_is_not_revived_under_require() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let home = own_reports_dir().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let settings = home.join(".claude/settings.json");
        std::fs::write(
            &settings,
            r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#,
        )
        .unwrap();
        let req = ReviveRequest {
            paths: Paths {
                home,
                ..own_paths()
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1);
        assert!(
            out.starts_with(&format!(
                "failed lead-h: sandbox: lead-h can't run sandboxed: your Claude settings \
                 loosen its sandbox: {}: sandbox.excludedCommands runs \"docker *\" outside it;",
                settings.display()
            )),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_lead_whose_worktree_holds_zero_byte_settings_placeholders_is_revived_into_its_sandbox() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let claude = worktree_path(&own_repo(), "lead-h").join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        for name in ["settings.json", "settings.local.json"] {
            std::fs::write(claude.join(name), "").unwrap();
        }
        let req = request();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("can't parse it"), "{out}");
        let settings = sandbox::settings_file(&req.paths, "lead-h");
        assert!(
            herdr.started()[0]
                .args
                .contains(&settings.display().to_string()),
            "{:?}",
            herdr.started()
        );
    }

    #[test]
    fn a_lead_with_an_arg_outside_the_allowlist_is_not_revived_under_require() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut adopted = unkept_lead("lead-h", cwd.path());
        adopted.claude_args = vec!["--dangerously-skip-permissions".into()];
        let mut ledger = ledger([adopted]);
        let req = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1);
        assert!(
            out.starts_with(
                "failed lead-h: sandbox: lead-h can't run sandboxed: its args may loosen its \
                 sandbox or permissions: --dangerously-skip-permissions, from the args it was \
                 started with; a lead takes only --model, --effort, --verbose and \
                 --permission-mode default, manual, auto or plan, so retire it and start it again with \
                 loopherd lead h, without those,"
            ),
            "{out}"
        );
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_lead_with_an_arg_outside_the_allowlist_is_revived_with_a_warning_under_prefer() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut adopted = unkept_lead("lead-h", cwd.path());
        adopted.claude_args = vec!["--add-dir".into(), "/srv".into()];
        let mut ledger = ledger([adopted]);
        let req = ReviveRequest {
            name: Some("lead-h".into()),
            ..request()
        };
        std::fs::write(
            req.paths.herds_dir().join("h.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                own_repo()
            ),
        )
        .unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(
                "lead-h starts with an arg that may loosen its sandbox or permissions: \
                 --add-dir /srv, from the args it was started with"
            ),
            "{out}"
        );
        assert_eq!(herdr.started().len(), 1);
    }

    #[test]
    fn a_lead_kept_with_its_own_mcp_config_from_before_resumes_without_it() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = request();
        let kept = sandbox::Lead {
            herd: "h".into(),
            args: [
                "--mcp-config",
                "a.json",
                "b.json",
                "--strict-mcp-config",
                "--model",
                "opus",
            ]
            .map(String::from)
            .into(),
            path: None,
        };
        std::fs::write(
            req.paths.config_dir().join("sandbox/lead-h.lead.json"),
            serde_json::to_string(&kept).unwrap(),
        )
        .unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let args = &herdr.started()[0].args;
        assert_eq!(
            args[..4],
            ["--resume", "sess-lead-h", "--model", "opus"],
            "{args:?}"
        );
        assert!(
            !args
                .iter()
                .any(|a| a.ends_with("a.json") || a.ends_with("b.json")),
            "{args:?}"
        );
    }

    #[test]
    fn a_revived_lead_keeps_its_created_time() {
        let cwd = tempfile::tempdir().unwrap();
        let alive = herdr().with_live_agent(Some("lead-a"), Some("sess-lead-a"), "w1:p4");
        let mut ledger = ledger([lead("lead-a", cwd.path()), lead("lead-b", cwd.path())]);

        let (out, _) = run(&alive, &mut ledger, &request());

        assert!(out.contains("alive lead-a"), "{out}");
        assert!(out.contains("resumed lead-b"), "{out}");
        for name in ["lead-a", "lead-b"] {
            assert_eq!(ledger.0[name].created, "2026-10-31T00:00:00Z", "{name}");
        }
    }

    #[test]
    fn workers_are_never_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("b"), Some("sess-b"), "w1:p4");
        let mut ledger = ledger([record("a", cwd.path()), record("b", cwd.path())]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "resumed a w1:p1\nalive b w1:p4");
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_resumed_at_a_dialog_is_reported_blocked_and_not_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedThenIdle;
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            (
                "blocked lead-h w1:p1 (its pane waits on a question of Claude's, so not prompted: \
                 answer it in pane w1:p1, then run loopherd revive --name lead-h)",
                0
            )
        );
        assert_eq!(herdr.agent("lead-h").unwrap().status, AgentStatus::Blocked);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn an_alive_lead_at_a_dialog_is_not_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.set_status("lead-h", AgentStatus::Blocked);
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p4 (blocked: its pane waits on a question of Claude's, so not \
                 prompted: answer it in pane w1:p4, then run loopherd revive --name lead-h)",
                0
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_retired_lead_is_skipped_and_not_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([AgentRecord {
            retired: true,
            ..lead("lead-h", cwd.path())
        }]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "skipped lead-h: retired");
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn each_unretired_lead_gets_its_broker_started_when_none_runs() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr()
            .with_live_agent(Some("lead-a"), Some("sess-lead-a"), "w1:p4")
            .with_live_agent(Some("x"), Some("sess-x"), "w1:p5");
        let mut ledger = ledger([
            lead("lead-a", cwd.path()),
            AgentRecord {
                retired: true,
                ..lead("lead-r", cwd.path())
            },
            record("x", cwd.path()),
        ]);
        let req = ReviveRequest {
            broker: |paths, lead| {
                let file = paths.state_dir().join("brokers-started");
                let mut started = std::fs::read_to_string(&file).unwrap_or_default();
                started += &format!("{lead}\n");
                std::fs::create_dir_all(paths.state_dir())?;
                std::fs::write(&file, started)?;
                Ok(true)
            },
            ..request()
        };

        let (_, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0);
        let started = std::fs::read_to_string(own_paths().state_dir().join("brokers-started"));
        assert_eq!(started.unwrap(), "lead-a\n");
    }

    #[test]
    fn a_lead_whose_kept_path_revive_changes_has_its_broker_restarted_not_just_started() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-a"), Some("sess-lead-a"), "w1:p4");
        let mut ledger = ledger([lead("lead-a", cwd.path()), lead("lead-old", cwd.path())]);
        let old = sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        std::fs::write(
            own_paths().config_dir().join("sandbox/lead-old.lead.json"),
            serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        fn note(paths: &Paths, line: String) -> Result<()> {
            let file = paths.state_dir().join("brokers");
            let mut lines = std::fs::read_to_string(&file).unwrap_or_default();
            lines += &line;
            std::fs::create_dir_all(paths.state_dir())?;
            Ok(std::fs::write(&file, lines)?)
        }
        let req = ReviveRequest {
            broker: |paths, lead| note(paths, format!("started {lead}\n")).map(|()| true),
            restart_broker: |paths, lead, within| {
                let within = humantime::format_duration(within);
                note(paths, format!("restarted {lead} within {within}\n"))
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        let brokers = std::fs::read_to_string(own_paths().state_dir().join("brokers")).unwrap();
        assert_eq!(brokers, "started lead-a\nrestarted lead-old within 30s\n");
        let kept = sandbox::Lead::kept(&own_paths(), "lead-old")
            .unwrap()
            .unwrap();
        assert!(kept.path.is_some(), "revive records the PATH");
    }

    #[test]
    fn a_restart_onto_a_changed_path_that_fails_before_starting_is_still_owed() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-old", cwd.path())]);
        let old = sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        std::fs::write(
            own_paths().config_dir().join("sandbox/lead-old.lead.json"),
            serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        let req = ReviveRequest {
            restart_broker: |_, _, _| anyhow::bail!("find the loopherd binary"),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1, "{out}");
        assert!(broker::restart_owed(&own_paths(), "lead-old"));
    }

    #[test]
    fn a_changed_path_during_a_running_restart_neither_retries_nor_fails() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-old", cwd.path())]);
        let old = sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        std::fs::write(
            own_paths().config_dir().join("sandbox/lead-old.lead.json"),
            serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        let restarting = broker::testing::hold_restart(&own_paths(), "lead-old");
        let req = ReviveRequest {
            restart_broker: |_, _, _| panic!("a running restart refuses a second"),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("warning"), "{out}");
        drop(restarting);
        assert!(broker::restart_owed(&own_paths(), "lead-old"));
    }

    #[test]
    fn a_restart_that_takes_its_lock_after_revives_check_neither_warns_nor_fails() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-old", cwd.path())]);
        let old = sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        std::fs::write(
            own_paths().config_dir().join("sandbox/lead-old.lead.json"),
            serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        let req = ReviveRequest {
            restart_broker: |paths, lead, within| {
                let _restarting = broker::testing::hold_restart(paths, lead);
                broker::testing::restart_broker(paths, lead, within)
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("warning"), "{out}");
        assert!(broker::restart_owed(&own_paths(), "lead-old"));
    }

    #[test]
    fn a_restart_refused_as_a_lead_holds_its_lock_is_still_a_failure() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        broker::testing::owe_restart(&own_paths(), "lead-h");
        let _held = broker::testing::hold_restart_read_only(&own_paths(), "lead-h");
        let req = ReviveRequest {
            restart_broker: broker::testing::restart_broker,
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1, "{out}");
        assert!(out.contains(&refused_by_an_unrecorded_hold()), "{out}");
    }

    /// Revive's warning when `lead-h`'s restart lock is held and names no restart (D497).
    fn refused_by_an_unrecorded_hold() -> String {
        format!(
            "warning lead-h: its broker wasn't restarted onto its PATH, which a later revive \
             retries: another loopherd broker-restart lead-h is running, or a process (a \
             sandboxed lead's loopherd, say) holds {} locked",
            own_paths()
                .config_dir()
                .join("broker/lead-h.restart")
                .display()
        )
    }

    #[test]
    fn a_restart_slow_to_record_its_pid_neither_warns_nor_fails() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        broker::testing::owe_restart(&own_paths(), "lead-h");
        let req = ReviveRequest {
            restart_broker: |paths, lead, within| {
                let _restarting = broker::testing::hold_restart_unrecorded(paths, lead);
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(300));
                        broker::testing::record_restart(paths, lead);
                    });
                    broker::testing::restart_broker(paths, lead, within)
                })
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("warning"), "{out}");
    }

    #[test]
    fn a_restart_that_never_records_its_pid_is_still_a_failure() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        broker::testing::owe_restart(&own_paths(), "lead-h");
        let restarting = broker::testing::hold_restart_unrecorded(&own_paths(), "lead-h");
        let req = ReviveRequest {
            restart_broker: broker::testing::restart_broker,
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 1, "{out}");
        assert!(out.contains(&refused_by_an_unrecorded_hold()), "{out}");
        drop(restarting);
        assert!(broker::restart_owed(&own_paths(), "lead-h"));
    }

    /// A ledger whose update panics, as a revive killed just after relaunching a member.
    struct KilledOnUpdate(MemLedger);

    impl Ledger for KilledOnUpdate {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
            self.0.entries()
        }
        fn record(&mut self, record: AgentRecord) -> Result<()> {
            self.0.record(record)
        }
        fn update(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            panic!("killed");
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.0.remove_herd(herd, before)
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.0.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_revive_killed_after_keeping_a_changed_path_leaves_the_restart_owed() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = KilledOnUpdate(ledger([lead("lead-old", cwd.path())]));
        let old = sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        std::fs::write(
            own_paths().config_dir().join("sandbox/lead-old.lead.json"),
            serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        let req = ReviveRequest {
            restart_broker: |_, _, _| panic!("the broker step is never reached"),
            ..request()
        };

        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
                s.to_string()
            })
        }));

        assert!(killed.is_err());
        let kept = sandbox::Lead::kept(&own_paths(), "lead-old")
            .unwrap()
            .unwrap();
        assert!(kept.path.is_some(), "revive kept the new PATH");
        assert!(broker::restart_owed(&own_paths(), "lead-old"));
    }

    #[test]
    fn a_lead_whose_broker_restart_is_owed_has_it_restarted_though_its_path_is_unchanged() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        crate::broker::testing::owe_restart(&own_paths(), "lead-h");
        let req = ReviveRequest {
            broker: |_, lead| anyhow::bail!("started {lead}'s broker, not restarted it"),
            restart_broker: |_, lead, _| anyhow::bail!("{lead}'s broker didn't stop"),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            (
                "warning lead-h: its broker wasn't restarted onto its PATH, which a later revive \
                 retries: lead-h's broker didn't stop\n\
                 alive lead-h w1:p4 (prompted to re-arm its watch)",
                1
            )
        );
    }

    #[test]
    fn a_lead_whose_broker_restart_is_under_way_is_not_restarted_again() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        crate::broker::testing::owe_restart(&own_paths(), "lead-h");
        let _restarting = crate::broker::testing::hold_restart(&own_paths(), "lead-h");
        let req = ReviveRequest {
            broker: |_, _| Ok(false),
            restart_broker: |_, lead, _| anyhow::bail!("another loopherd broker-restart {lead}"),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (prompted to re-arm its watch)", 0)
        );
    }

    #[test]
    fn a_lead_on_another_herdr_gets_no_broker_from_this_revive() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        let mut ledger = ledger([on_socket(
            lead("lead-live", cwd.path()),
            Some("/run/live.sock"),
        )]);
        let req = ReviveRequest {
            broker: |_, lead| anyhow::bail!("started a broker for {lead}"),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            ("skipped lead-live: recorded on /run/live.sock", 0)
        );
    }

    #[test]
    fn a_broker_revive_cannot_start_is_a_failure_naming_why() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            broker: |_, _| anyhow::bail!("no binary"),
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            (
                "warning lead-h: its broker didn't start: no binary\n\
                 alive lead-h w1:p4 (prompted to re-arm its watch)",
                1
            )
        );
    }

    #[test]
    fn a_broker_whose_lock_a_recorded_pid_keeps_is_a_failure_naming_the_pid() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            broker: |_, _| {
                Err(LockHeld {
                    pid: Some(7),
                    why: "held by pid 7".into(),
                }
                .into())
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            (
                "warning lead-h: its broker didn't start, as a broker (pid 7) still holds its \
                 lock with nothing recorded, which revive doesn't stop: held by pid 7\n\
                 alive lead-h w1:p4 (prompted to re-arm its watch)",
                1
            )
        );
    }

    #[test]
    fn a_broker_whose_lock_a_pidless_holder_keeps_is_a_failure_claiming_no_broker() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            broker: |_, _| {
                Err(LockHeld {
                    pid: None,
                    why: "held by a process that recorded no pid".into(),
                }
                .into())
            },
            ..request()
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(
            (out.as_str(), code),
            (
                "warning lead-h: its broker didn't start, as something that recorded no pid still \
                 holds its lock, which revive doesn't stop: held by a process that recorded no \
                 pid\n\
                 alive lead-h w1:p4 (prompted to re-arm its watch)",
                1
            )
        );
    }

    #[test]
    fn a_re_arm_prompt_herdr_refuses_is_a_failure_after_the_resume() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.fail_prompt = true;
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            (
                "resumed lead-h w1:p1 (re-arm failed: prompt refused; run loopherd revive --name lead-h)",
                1
            )
        );
        assert_eq!(ledger.0["lead-h"].pane_id, "w1:p1");
    }

    #[test]
    fn dry_run_shows_which_leads_would_be_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let _watch = hold_watch(state.path(), "lead-w");
        let herdr = herdr()
            .with_live_agent(Some("lead-a"), Some("sess-lead-a"), "w1:p4")
            .with_live_agent(Some("lead-w"), Some("sess-lead-w"), "w1:p5");
        let mut ledger = ledger([
            lead("lead-a", cwd.path()),
            lead("lead-s", cwd.path()),
            lead("lead-w", cwd.path()),
            record("x", cwd.path()),
        ]);
        let req = ReviveRequest {
            dry_run: true,
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            ..request()
        };
        let (out, _) = run(&herdr, &mut ledger, &req);
        assert_eq!(
            out,
            format!(
                "alive lead-a w1:p4 (would prompt: {REARM_PROMPT})\n\
                 would resume lead-s in a new tab in workspace loopherd (would prompt: {REARM_PROMPT})\n\
                 alive lead-w w1:p5 (watch running)\n\
                 would resume x in a new tab in workspace loopherd"
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    fn on_socket(record: AgentRecord, socket: Option<&str>) -> AgentRecord {
        AgentRecord {
            socket: socket.map(PathBuf::from),
            ..record
        }
    }

    /// Mailboxes in `reports_dir`, and the revive lock in its `reports/`.
    fn startup(reports_dir: &Path) -> ReviveRequest {
        ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(reports_dir)),
            watch_locks: WatchLocks::in_dir(reports_dir),
            locks: std::sync::Arc::new(crate::brief_lock::FileLocks::new(reports_dir)),
            startup: Some("/run/dev.sock".into()),
            server: Some(SERVER),
            ..request()
        }
    }

    #[test]
    fn a_startup_revive_touches_only_entries_recorded_on_the_hooks_socket() {
        for (here, touched, other) in [
            ("/run/dev.sock", "dev", "live"),
            ("/run/live.sock", "live", "dev"),
        ] {
            let cwd = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let mut herdr = herdr();
            herdr.socket = Some(here.into());
            let mut ledger = ledger([
                on_socket(record("dev", cwd.path()), Some("/run/dev.sock")),
                on_socket(record("live", cwd.path()), Some("/run/live.sock")),
                on_socket(record("unknown", cwd.path()), None),
            ]);
            let before = ledger.0.clone();
            let req = ReviveRequest {
                startup: Some(here.into()),
                ..startup(state.path())
            };

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert_eq!((out, code), (format!("resumed {touched} w1:p1"), 0));
            let started: Vec<_> = herdr.started().into_iter().map(|s| s.name).collect();
            assert_eq!(started, [touched]);
            assert_eq!(ledger.0[other], before[other], "{here}");
            assert_eq!(ledger.0["unknown"], before["unknown"], "{here}");
        }
    }

    #[test]
    fn a_manual_revive_skips_entries_recorded_on_another_servers_socket() {
        for (here, touched, other) in [
            ("/run/dev.sock", "dev", "live"),
            ("/run/live.sock", "live", "dev"),
        ] {
            let cwd = tempfile::tempdir().unwrap();
            let mut herdr = herdr();
            herdr.socket = Some(here.into());
            let mut ledger = ledger([
                on_socket(record("dev", cwd.path()), Some("/run/dev.sock")),
                on_socket(record("live", cwd.path()), Some("/run/live.sock")),
            ]);
            let before = ledger.0.clone();

            let (out, code) = run(&herdr, &mut ledger, &request());

            let skipped = format!("skipped {other}: recorded on /run/{other}.sock");
            let mut lines: Vec<_> = out.lines().collect();
            lines.sort_unstable();
            assert_eq!(
                lines,
                [format!("resumed {touched} w1:p1"), skipped],
                "{here}"
            );
            assert_eq!(code, 0, "{here}");
            let started: Vec<_> = herdr.started().into_iter().map(|s| s.name).collect();
            assert_eq!(started, [touched], "{here}");
            assert_eq!(ledger.0[other], before[other], "{here}");
            assert_eq!(
                ledger.0[touched].socket.as_deref(),
                Some(Path::new(here)),
                "{here}"
            );
        }
    }

    #[test]
    fn a_manual_dry_run_and_a_named_revive_also_skip_another_servers_entry() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        for req in [
            ReviveRequest {
                dry_run: true,
                ..request()
            },
            ReviveRequest {
                name: Some("live".into()),
                ..request()
            },
        ] {
            let mut ledger = ledger([on_socket(
                record("live", cwd.path()),
                Some("/run/live.sock"),
            )]);
            let (out, _) = run(&herdr, &mut ledger, &req);
            assert_eq!(out, "skipped live: recorded on /run/live.sock");
        }
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
    }

    /// Lists `stale` while `update` sees `current`, as when another
    /// command writes the ledger mid-revive.
    struct StaleLedger {
        stale: MemLedger,
        current: MemLedger,
    }

    impl Ledger for StaleLedger {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            self.stale.entries()
        }
        fn record(&mut self, record: AgentRecord) -> Result<()> {
            self.current.record(record)
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.current.update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.current.remove_herd(herd, before)
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.current.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_socket_recorded_since_revive_read_the_ledger_fails_the_entry_and_saves_nothing() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        let mut ledger = StaleLedger {
            stale: ledger([on_socket(record("a", cwd.path()), None)]),
            current: ledger([on_socket(record("a", cwd.path()), Some("/run/live.sock"))]),
        };
        let before = ledger.current.0.clone();

        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &request(), &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert_eq!(
            (out.as_str(), code),
            (
                "failed a: ledger: recorded on /run/live.sock since revive read the ledger; \
                 its resumed session is left running in pane w1:p1",
                1
            )
        );
        assert_eq!(ledger.current.0, before);
    }

    #[test]
    #[cfg(unix)]
    fn a_socket_recorded_through_a_symlinked_dir_is_the_same_server() {
        let cwd = tempfile::tempdir().unwrap();
        let dirs = tempfile::tempdir().unwrap();
        let real = dirs.path().join("real");
        let link = dirs.path().join("link");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let recorded = link.join("herdr.sock");
        let mut herdr = herdr();
        herdr.socket = Some(real.join("herdr.sock"));
        let mut ledger = ledger([AgentRecord {
            socket: Some(recorded.clone()),
            ..record("a", cwd.path())
        }]);

        let (out, _) = run(&herdr, &mut ledger, &request());

        assert_eq!(out, "resumed a w1:p1");
        assert_eq!(ledger.0["a"].socket, Some(recorded));
    }

    #[test]
    fn a_manual_revive_records_the_reached_socket_for_an_entry_with_none() {
        let cwd = tempfile::tempdir().unwrap();
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        let mut ledger = ledger([on_socket(record("a", cwd.path()), None)]);
        let (out, _) = run(&herdr, &mut ledger, &request());
        assert_eq!(out, "resumed a w1:p1");
        assert_eq!(
            ledger.0["a"].socket.as_deref(),
            Some(Path::new("/run/dev.sock"))
        );
    }

    #[test]
    fn a_startup_revive_with_nothing_to_revive_starts_nothing() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut herdr = herdr().with_live_agent(Some("a"), Some("sess-a"), "w1:p4");
        herdr.socket = Some("/run/dev.sock".into());
        for records in [
            vec![],
            vec![on_socket(record("a", cwd.path()), Some("/run/dev.sock"))],
        ] {
            let mut ledger = ledger(records);
            let (out, code) = run(&herdr, &mut ledger, &startup(state.path()));
            assert!(out.is_empty() || out == "alive a w1:p4", "{out}");
            assert_eq!(code, 0, "{out}");
        }
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
    }

    fn notes(dir: &Path, name: &str) -> Vec<String> {
        let (entries, skipped) = FileMailboxes::at(dir).history(name).unwrap();
        let warnings: Vec<_> = skipped.into_iter().collect();
        assert!(warnings.is_empty(), "{warnings:?}");
        entries
            .iter()
            .filter_map(|e| match &e.body {
                crate::report::Body::Note { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn dev_herdr() -> FakeHerdr {
        let mut herdr = herdr();
        herdr.socket = Some("/run/dev.sock".into());
        herdr
    }

    fn dev(record: AgentRecord) -> AgentRecord {
        on_socket(record, Some("/run/dev.sock"))
    }

    #[test]
    fn a_startup_revive_leaves_a_note_for_each_lead_it_revives() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = dev_herdr();
        let mut ledger = ledger([
            dev(lead("lead-h", cwd.path())),
            dev(record("w", cwd.path())),
        ]);

        let (out, code) = run(&herdr, &mut ledger, &startup(state.path()));

        assert_eq!(code, 0, "{out}");
        assert_eq!(
            notes(state.path(), "lead-h"),
            ["herdr's startup revive: resumed lead-h w1:p1 (prompted to re-arm its watch)"]
        );
        assert!(notes(state.path(), "w").is_empty());
    }

    #[test]
    fn a_startup_revive_notes_a_lead_whose_handoff_is_waiting_without_prompting_it() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = startup(state.path());
        hand_off(&req, "lead-h", None);

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert!(herdr.prompts().is_empty());
        assert_eq!(
            notes(state.path(), "lead-h"),
            [
                "herdr's startup revive: alive lead-h w1:p1 (lead-h handed off, so not prompted: \
              loopherd restart lead-h once its herd resumes)"
            ]
        );
    }

    #[test]
    fn a_startup_revive_names_a_waiting_lead_for_a_restart_when_herdr_never_starts_its_pane() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.resume_pending("w1:p1", None, 0);
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(50),
            ..startup(state.path())
        };
        hand_off(&req, "lead-h", None);

        let (out, code) = run(&herdr, &mut ledger, &req);

        let line = "alive lead-h w1:p1 (lead-h handed off, so not prompted: \
                    loopherd restart lead-h once its herd resumes; its sandbox couldn't be \
                    checked: herdr hasn't started pane w1:p1 to resume its Claude after 50ms; \
                    it does once a client attaches)";
        assert_eq!((out.as_str(), code), (line, 0));
        assert_eq!(
            notes(state.path(), "lead-h"),
            [format!("herdr's startup revive: {line}")]
        );
    }

    #[test]
    fn a_startup_revive_ends_the_stale_watch_of_a_waiting_lead_whose_pane_herdr_hasnt_started() {
        for (dry_run, line) in [
            (
                false,
                "alive lead-h w1:p1 (ended stale watch pid 4242; lead-h handed off, \
                 so not prompted: loopherd restart lead-h once its herd resumes; its sandbox \
                 couldn't be checked: herdr hasn't started pane w1:p1 to resume its Claude after 50ms; \
                 it does once a client attaches)",
            ),
            (
                true,
                "alive lead-h w1:p1 (would end stale watch pid 4242; lead-h handed off, \
                 so would not prompt: loopherd restart lead-h once its herd resumes; its sandbox \
                 couldn't be checked: herdr hasn't started pane w1:p1 to resume its Claude yet; \
                 it does once a client attaches)",
            ),
        ] {
            let cwd = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            run_watch(state.path(), "lead-h", 4242);
            let herdr = alive_lead_herdr();
            herdr.resume_pending("w1:p1", None, 0);
            let procs = lead_pane_with(4242, 1, &["loopherd", "watch"]);
            let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
            let req = ReviveRequest {
                settle_timeout: Duration::from_millis(50),
                dry_run,
                ..startup(state.path())
            };
            hand_off(&req, "lead-h", None);

            let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
                .unwrap()
                .report();

            assert_eq!((out.as_str(), code), (line, 0), "dry run {dry_run}");
            assert!(herdr.prompts().is_empty());
        }
    }

    #[test]
    fn a_startup_revive_resumes_a_waiting_lead_without_prompting_it() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = dev_herdr();
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = startup(state.path());
        hand_off(&req, "lead-h", None);
        // The start a file ledger writes when revive resumes it; the mem ledger writes none.
        let resumed = Entry::new(SystemTime::now(), Body::Start { resumed: true });
        req.mailboxes.append("lead-h", &resumed).unwrap();

        let (out, code) = run(&herdr, &mut ledger, &req);

        let line = "resumed lead-h w1:p1 (lead-h handed off, so not prompted: \
                    loopherd restart lead-h once its herd resumes)";
        assert_eq!((out.as_str(), code), (line, 0));
        assert!(herdr.prompts().is_empty());
        assert_eq!(
            notes(state.path(), "lead-h"),
            [format!("herdr's startup revive: {line}")]
        );
    }

    #[test]
    fn a_startup_revive_leaves_a_note_for_a_lead_it_skips_for_a_subagent_view() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.set_screen("w1:p1", SUBAGENT_PROMPT);
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);

        let (out, code) = run(&herdr, &mut ledger, &startup(state.path()));

        assert_eq!(code, 1, "{out}");
        assert_eq!(
            notes(state.path(), "lead-h"),
            [format!(
                "herdr's startup revive: alive lead-h w1:p1{SKIPPED_REARM}"
            )]
        );
    }

    #[test]
    fn a_startup_revive_leaves_a_note_for_a_lead_it_fails_to_start() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut herdr = dev_herdr();
        herdr.startup = Startup::Fails;
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);

        let (out, code) = run(&herdr, &mut ledger, &startup(state.path()));

        assert_eq!(code, 1, "{out}");
        assert_eq!(
            notes(state.path(), "lead-h"),
            ["herdr's startup revive: failed lead-h: start: claude exited during startup"]
        );
    }

    #[test]
    fn a_startup_revive_leaves_a_note_for_an_alive_lead_it_prompts() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);

        run(&herdr, &mut ledger, &startup(state.path()));

        assert_eq!(
            notes(state.path(), "lead-h"),
            ["herdr's startup revive: alive lead-h w1:p1 (prompted to re-arm its watch)"]
        );
    }

    #[test]
    fn a_startup_dry_run_leaves_no_notes() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = dev_herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        herdr.set_screen("w1:p4", SUBAGENT_PROMPT);
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = ReviveRequest {
            dry_run: true,
            ..startup(state.path())
        };

        run(&herdr, &mut ledger, &req);

        assert!(notes(state.path(), "lead-h").is_empty());
    }

    #[test]
    fn a_startup_revive_leaves_no_note_for_a_lead_already_running_its_watch() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let _watch = hold_watch(state.path(), "lead-h");
        let herdr = dev_herdr().with_live_agent(Some("lead-h"), Some("sess-lead-h"), "w1:p4");
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);

        let (out, code) = run(&herdr, &mut ledger, &startup(state.path()));

        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p4 (watch running)", 0)
        );
        assert!(notes(state.path(), "lead-h").is_empty());
    }

    #[test]
    fn a_manual_revive_leaves_no_notes() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([lead("lead-h", cwd.path())]);
        let req = ReviveRequest {
            mailboxes: std::sync::Arc::new(FileMailboxes::at(state.path())),
            watch_locks: WatchLocks::in_dir(state.path()),
            ..request()
        };

        let (out, _) = run(&herdr, &mut ledger, &req);

        assert_eq!(out, "resumed lead-h w1:p1 (prompted to re-arm its watch)");
        assert!(notes(state.path(), "lead-h").is_empty());
    }

    #[test]
    fn a_revive_beside_a_startup_one_waits_then_finds_its_member_alive() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("ledger.json");
        crate::ledger::FileLedger::new(path.clone())
            .record(dev(record("a", cwd.path())))
            .unwrap();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let first_call = AtomicBool::new(true);
        let mut herdr = dev_herdr();
        // Holds the first revive, and only it, inside its first `agent list`.
        herdr.on_agents = Some(Box::new(move || {
            if first_call.swap(false, Ordering::SeqCst) {
                entered_tx.send(()).unwrap();
                let _ = released.lock().unwrap().recv();
            }
        }));
        let manual_req = ReviveRequest {
            startup: None,
            ..startup(state.path())
        };
        let run_on = |req: &ReviveRequest| {
            let mut ledger = crate::ledger::FileLedger::new(path.clone());
            revive(&herdr, &herdr_server(), &mut ledger, req, &|s| {
                s.to_string()
            })
            .unwrap()
        };

        let (first, manual) = std::thread::scope(|scope| {
            let first = scope.spawn(|| run_on(&startup(state.path())));
            entered.recv().unwrap();
            let manual = scope.spawn(|| run_on(&manual_req));
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                !manual.is_finished(),
                "the manual revive ran during the startup one"
            );
            drop(release);
            (first.join().unwrap(), manual.join().unwrap())
        });

        assert_eq!(first.lines, ["resumed a w1:p1"]);
        assert_eq!(manual.lines, ["alive a w1:p1"]);
        assert_eq!(herdr.started().len(), 1);
    }

    #[test]
    fn a_revive_gives_up_on_one_that_never_ends() {
        let state = tempfile::tempdir().unwrap();
        fs::create_dir(state.path().join("reports")).unwrap();
        let held = File::create(state.path().join("reports/revive.lock")).unwrap();
        let _held = Lock::try_take(held).unwrap().unwrap();
        let req = ReviveRequest {
            lock_timeout: Duration::from_millis(100),
            ..startup(state.path())
        };

        let err = revive(&dev_herdr(), &herdr_server(), &mut ledger([]), &req, &|s| {
            s.to_string()
        })
        .unwrap_err();

        assert!(
            format!("{err:#}").starts_with("another revive is still running after 100ms"),
            "{err:#}"
        );
    }

    #[test]
    fn an_entry_without_a_session_cannot_be_resumed() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = herdr();
        let mut ledger = ledger([AgentRecord {
            session_id: None,
            ..record("a", cwd.path())
        }]);
        let (out, code) = run(&herdr, &mut ledger, &request());
        assert_eq!(
            (out.as_str(), code),
            ("skipped a: no session ID recorded", 0)
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn the_skills_force_check_quotes_the_rearm_prompts_opening() {
        let marker = "You were revived after a restart";
        assert!(REARM_PROMPT.starts_with(marker), "{REARM_PROMPT}");
        let quoted = format!("`{marker}`");
        let skill = crate::skill::tests::corpus()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(skill.matches(&quoted).count(), 2, "{skill}");
    }

    #[test]
    fn the_rearm_prompt_points_to_the_skills_lead_section_only() {
        assert!(
            REARM_PROMPT.contains(
                "then read the skill's Lead section (`loopherd --skill --section lead`, not the whole \
                 skill) and re-arm your watch as it says."
            ),
            "{REARM_PROMPT}"
        );
        assert!(crate::skill::section("lead").is_some());
        assert!(!REARM_PROMPT.contains("docs/"), "{REARM_PROMPT}");
    }

    #[test]
    fn the_rearm_prompt_reads_only_recent_reports() {
        assert!(
            REARM_PROMPT.contains(
                "`loopherd reports --all --tail 40` (for a fuller history, \
                 `--since <time>` or plain `--all`)"
            ),
            "{REARM_PROMPT}"
        );
    }

    const SERVER: u32 = 10;

    /// The hook's parent: a herdr server started at tick 100.
    fn herdr_server() -> FakeProcs {
        let mut procs = FakeProcs::default();
        procs.add(SERVER, "/usr/bin/herdr", 1, 100);
        procs
    }

    /// [`herdr_server`] and a pane holding shell 20, with `parent` and `start`.
    fn shell_under(herdr: &FakeHerdr, parent: u32, start: u64) -> FakeProcs {
        let pane = herdr.add_tab("w1", "scratch", Path::new("/tmp"), true);
        herdr.set_shell_pid(&pane, Some(20));
        let mut procs = herdr_server();
        procs.add(20, "/bin/bash", parent, start);
        procs
    }

    fn run_startup(
        herdr: &FakeHerdr,
        procs: &dyn Procs,
        lead: AgentRecord,
        state: &Path,
    ) -> String {
        let mut ledger = ledger([dev(lead)]);
        revive(herdr, procs, &mut ledger, &startup(state), &|s| {
            s.to_string()
        })
        .unwrap()
        .report()
        .0
    }

    /// A live lead in a pane of its own, `w1:p1`, whose shell herdr doesn't report.
    fn alive_lead_herdr() -> FakeHerdr {
        let herdr = dev_herdr();
        let pane = herdr.add_tab("w1", "lead-h", Path::new("/tmp"), false);
        herdr.with_live_agent(Some("lead-h"), Some("sess-lead-h"), &pane)
    }

    fn record_brokers(paths: &Paths, lead: &str) -> Result<bool> {
        let file = paths.state_dir().join("brokers-started");
        let started = std::fs::read_to_string(&file).unwrap_or_default();
        std::fs::create_dir_all(paths.state_dir())?;
        std::fs::write(&file, format!("{started}{lead}\n"))?;
        Ok(true)
    }

    #[test]
    fn a_brokers_only_startup_starts_alive_leads_brokers_and_resumes_prompts_and_notes_nothing() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let mut ledger = ledger([
            dev(lead("lead-h", cwd.path())),
            dev(lead("lead-d", cwd.path())),
            dev(AgentRecord {
                retired: true,
                ..lead("lead-r", cwd.path())
            }),
            dev(record("w", cwd.path())),
        ]);
        let req = ReviveRequest {
            brokers_only: true,
            broker: record_brokers,
            ..startup(state.path())
        };

        let (out, code) = run(&herdr, &mut ledger, &req);

        assert_eq!(code, 0, "{out}");
        assert_eq!(
            out,
            "skipped lead-d: revive on startup is off\n\
             alive lead-h w1:p1\n\
             skipped lead-r: retired\n\
             skipped w: revive on startup is off"
        );
        let started = std::fs::read_to_string(own_paths().state_dir().join("brokers-started"));
        assert_eq!(started.unwrap(), "lead-h\n");
        assert!(herdr.started().is_empty());
        assert!(herdr.prompts().is_empty());
        assert!(notes(state.path(), "lead-h").is_empty());
        assert!(notes(state.path(), "lead-d").is_empty());
    }

    #[test]
    fn a_brokers_only_startup_starts_no_broker_on_a_dry_run_or_for_a_lead_on_another_socket() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let elsewhere = on_socket(lead("lead-h", cwd.path()), Some("/run/live.sock"));
        for (record, dry_run) in [(dev(lead("lead-h", cwd.path())), true), (elsewhere, false)] {
            let mut ledger = ledger([record]);
            let req = ReviveRequest {
                brokers_only: true,
                dry_run,
                broker: |_, lead| anyhow::bail!("started a broker for {lead}"),
                ..startup(state.path())
            };

            let (out, code) = run(&herdr, &mut ledger, &req);

            assert_eq!(code, 0, "{out}");
            assert!(herdr.prompts().is_empty());
        }
    }

    #[test]
    fn after_a_live_handoff_a_startup_revive_leaves_an_alive_lead_unprompted() {
        let cwd = tempfile::tempdir().unwrap();
        // A shell orphaned by the old server, or one older than the new server.
        for (parent, start) in [(1, 150), (SERVER, 50)] {
            let state = tempfile::tempdir().unwrap();
            let herdr = alive_lead_herdr();
            let procs = shell_under(&herdr, parent, start);

            let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

            assert_eq!(
                out,
                "alive lead-h w1:p1 (not prompted: herdr handed off live, so its session kept running)",
                "{parent} {start}"
            );
            assert!(herdr.prompts().is_empty());
            assert!(notes(state.path(), "lead-h").is_empty());
        }
    }

    #[test]
    fn after_a_live_handoff_a_lead_whose_handoff_is_waiting_is_named_for_a_restart() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let procs = shell_under(&herdr, 1, 150);
        hand_off(&startup(state.path()), "lead-h", None);

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        assert_eq!(
            out,
            "alive lead-h w1:p1 (lead-h handed off, so not prompted: \
             loopherd restart lead-h once its herd resumes)"
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn live_handoff_is_shells_outliving_the_server_and_anything_else_a_restart() {
        // Orphaned by the old server, older than the new one, its child, a tie.
        for (parent, start, handed_off) in [
            (1, 150, true),
            (SERVER, 50, true),
            (SERVER, 150, false),
            (SERVER, 100, false),
        ] {
            let herdr = alive_lead_herdr();
            let procs = shell_under(&herdr, parent, start);

            let live = live_handoff(&herdr, &procs, SERVER, &mut vec![]);

            assert_eq!(live, handed_off, "{parent} {start}");
        }
    }

    #[test]
    fn after_a_restart_a_startup_revive_prompts_an_alive_lead() {
        let cwd = tempfile::tempdir().unwrap();
        // A tie in start ticks counts as a restart.
        for start in [150, 100] {
            let state = tempfile::tempdir().unwrap();
            let herdr = alive_lead_herdr();
            let procs = shell_under(&herdr, SERVER, start);

            let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

            assert_eq!(
                out, "alive lead-h w1:p1 (prompted to re-arm its watch)",
                "{start}"
            );
            assert_eq!(herdr.prompts().len(), 1);
        }
    }

    #[test]
    fn a_startup_revive_waits_for_herdr_to_resume_an_alive_lead_then_re_arms_it() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.resume_pending("w1:p1", Some(3), 2);
        let procs = herdr_server();

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        assert_eq!(out, "alive lead-h w1:p1 (prompted to re-arm its watch)");
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_late_named_lead_still_waits_for_herdr_to_start_its_pane() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut herdr = dev_herdr();
        for lead in ["lead-a", "lead-b"] {
            let pane = herdr.add_tab("w1", lead, Path::new("/tmp"), false);
            herdr = herdr.with_live_agent(Some(lead), Some(&format!("sess-{lead}")), &pane);
        }
        herdr.resume_pending("w1:p2", Some(3), 0);
        let mut ledger = ledger([
            dev(lead("lead-a", cwd.path())),
            dev(lead("lead-b", cwd.path())),
        ]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(50),
            broker: |_, _| {
                std::thread::sleep(Duration::from_millis(100));
                Ok(true)
            },
            ..startup(state.path())
        };

        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-a w1:p1 (prompted to re-arm its watch)\n\
                 alive lead-b w1:p2 (prompted to re-arm its watch)",
                0
            )
        );
    }

    #[test]
    fn a_lead_whose_pane_starts_late_in_the_wait_still_has_time_to_boot() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.resume_pending("w1:p1", Some(12), 12);
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(200),
            poll_interval: Duration::from_millis(10),
            ..startup(state.path())
        };

        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert_eq!(
            (out.as_str(), code),
            ("alive lead-h w1:p1 (prompted to re-arm its watch)", 0)
        );
        assert_eq!(herdr.prompts(), rearmed("lead-h"));
    }

    #[test]
    fn a_lead_whose_claude_never_boots_fails_its_re_arm_once_its_boot_wait_ends() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.resume_pending("w1:p1", Some(0), u32::MAX);
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(20),
            ..startup(state.path())
        };

        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (re-arm failed: agent w1:p1 is no longer the pane \
                 foreground process: the agent isn't running in its pane yet; \
                 run loopherd revive --name lead-h)",
                1
            )
        );
    }

    #[test]
    fn leads_whose_claudes_never_boot_share_one_boot_wait_and_a_booted_one_is_still_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut herdr = dev_herdr();
        let mut leads = vec![];
        for n in 1..=9 {
            let name = format!("lead-{n}");
            let pane = herdr.add_tab("w1", &name, Path::new("/tmp"), false);
            herdr = herdr.with_live_agent(Some(&name), Some(&format!("sess-{name}")), &pane);
            if n < 9 {
                herdr.resume_pending(&pane, Some(0), u32::MAX);
            }
            leads.push(dev(lead(&name, cwd.path())));
        }
        let mut ledger = ledger(leads);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(500),
            poll_interval: Duration::from_millis(10),
            ..startup(state.path())
        };

        let begun = Instant::now();
        let (out, code) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();
        let took = begun.elapsed();

        assert_eq!(code, 1);
        assert_eq!(out.matches("re-arm failed").count(), 8, "{out}");
        assert_eq!(herdr.prompts(), rearmed("lead-9"));
        assert!(took >= req.settle_timeout, "took {took:?}");
        // The first lead spends the whole wait, so the rest try once each. Counted,
        // not timed: a slow runner can't add tries, and a wait per lead does.
        assert_eq!(herdr.boot_refusals()[1..], [1; 7]);
    }

    #[test]
    fn a_lead_herdr_never_resumes_fails_its_re_arm_saying_a_client_must_attach() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.resume_pending("w1:p1", None, 0);
        let procs = herdr_server();
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = ReviveRequest {
            settle_timeout: Duration::from_millis(50),
            ..startup(state.path())
        };

        let (out, code) = revive(&herdr, &procs, &mut ledger, &req, &|s| s.to_string())
            .unwrap()
            .report();

        assert_eq!(
            (out.as_str(), code),
            (
                "alive lead-h w1:p1 (re-arm failed: herdr hasn't started pane w1:p1 \
                 to resume its Claude after 50ms; it does once a client attaches; \
                 run loopherd revive --name lead-h)",
                1
            )
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_dry_run_says_herdr_hasnt_started_an_alive_leads_pane_without_waiting() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.resume_pending("w1:p1", None, 0);
        let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);
        let req = ReviveRequest {
            dry_run: true,
            settle_timeout: Duration::from_secs(600),
            ..startup(state.path())
        };

        let (out, _) = revive(&herdr, &herdr_server(), &mut ledger, &req, &|s| {
            s.to_string()
        })
        .unwrap()
        .report();

        assert_eq!(
            out,
            "alive lead-h w1:p1 (can't tell whether it would be prompted: herdr hasn't \
             started pane w1:p1 to resume its Claude yet; it does once a client attaches)"
        );
    }

    #[test]
    fn a_pane_with_no_shell_yet_leaves_a_startup_revive_treating_it_as_a_restart() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.add_tab("w1", "resuming", Path::new("/tmp"), false);
        let procs = herdr_server();

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        assert_eq!(out, "alive lead-h w1:p1 (prompted to re-arm its watch)");
    }

    #[test]
    fn after_a_live_handoff_a_lead_the_startup_revive_resumes_is_still_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = dev_herdr();
        let procs = shell_under(&herdr, 1, 50);

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        assert!(out.ends_with("(prompted to re-arm its watch)"), "{out}");
    }

    #[test]
    fn a_startup_revive_warns_when_the_servers_argv_disagrees_with_its_panes() {
        let cwd = tempfile::tempdir().unwrap();
        for (parent, argv, says) in [
            (
                SERVER,
                &["herdr", "server", "--handoff-import", "/s", "t"][..],
                "a restart",
            ),
            (1, &["herdr", "server"][..], "a live handoff"),
        ] {
            let state = tempfile::tempdir().unwrap();
            let herdr = alive_lead_herdr();
            let mut procs = shell_under(&herdr, parent, 150);
            procs.set_cmdline(SERVER, argv);

            let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

            assert!(
                out.starts_with(&format!(
                    "warning: herdr's panes say this startup follows {says}, but its server's argv disagrees"
                )),
                "{out}"
            );
        }
    }

    #[test]
    fn a_startup_revive_run_from_outside_herdr_treats_it_as_a_restart_and_notes_why() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let mut procs = shell_under(&herdr, 1, 50);
        procs.add(SERVER, "/bin/bash", 1, 100);

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        let warning = "warning: the hook's parent, pid 10, isn't a herdr server, \
                       so treating this startup as a restart";
        assert_eq!(
            out,
            format!("{warning}\nalive lead-h w1:p1 (prompted to re-arm its watch)")
        );
        assert_eq!(
            notes(state.path(), "lead-h"),
            [
                format!("herdr's startup revive: {warning}"),
                "herdr's startup revive: alive lead-h w1:p1 (prompted to re-arm its watch)".into(),
            ]
        );
    }

    #[test]
    fn a_startup_revive_that_cant_read_herdrs_shells_treats_it_as_a_restart() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut herdr = alive_lead_herdr();
        herdr.fail_shell_pid = true;
        let procs = shell_under(&herdr, 1, 50);

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        assert!(
            out.starts_with(
                "warning: can't tell a live handoff from a restart, so treating it as a restart: "
            ),
            "{out}"
        );
        assert!(
            out.ends_with("\nalive lead-h w1:p1 (prompted to re-arm its watch)"),
            "{out}"
        );
    }

    #[test]
    fn a_shell_that_has_exited_leaves_a_startup_revive_treating_it_as_a_restart() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        let pane = herdr.add_tab("w1", "scratch", Path::new("/tmp"), true);
        herdr.set_shell_pid(&pane, Some(20));

        let out = run_startup(
            &herdr,
            &herdr_server(),
            lead("lead-h", cwd.path()),
            state.path(),
        );

        assert_eq!(out, "alive lead-h w1:p1 (prompted to re-arm its watch)");
    }

    /// `FakeProcs` with no start time for one pid.
    struct Unstarted<'a>(&'a FakeProcs, u32);

    impl Procs for Unstarted<'_> {
        fn exe(&self, pid: u32) -> Option<PathBuf> {
            self.0.exe(pid)
        }
        fn parent(&self, pid: u32) -> Option<u32> {
            self.0.parent(pid)
        }
        fn start(&self, pid: u32) -> Option<u64> {
            (pid != self.1).then(|| self.0.start(pid)).flatten()
        }
        fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
            self.0.cmdline(pid)
        }
        fn resolve(&self, pid: u32, path: &str) -> Option<PathBuf> {
            self.0.resolve(pid, path)
        }
    }

    #[test]
    fn with_no_server_start_time_the_shells_parent_alone_decides() {
        let cwd = tempfile::tempdir().unwrap();
        for (parent, prompted) in [(SERVER, true), (1, false)] {
            let state = tempfile::tempdir().unwrap();
            let herdr = alive_lead_herdr();
            // Older than the server, which only a readable start time would show.
            let procs = shell_under(&herdr, parent, 50);
            let mut ledger = ledger([dev(lead("lead-h", cwd.path()))]);

            revive(
                &herdr,
                &Unstarted(&procs, SERVER),
                &mut ledger,
                &startup(state.path()),
                &|s| s.to_string(),
            )
            .unwrap();

            assert_eq!(herdr.prompts().len(), usize::from(prompted), "{parent}");
        }
    }

    #[test]
    fn a_pane_with_no_shell_yet_leaves_a_deciding_pane_to_decide() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = alive_lead_herdr();
        herdr.add_tab("w1", "resuming", Path::new("/tmp"), false);
        let procs = shell_under(&herdr, 1, 50);

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        assert_eq!(
            out,
            "alive lead-h w1:p1 (not prompted: herdr handed off live, so its session kept running)"
        );
    }

    #[test]
    fn after_a_live_handoff_a_lead_whose_own_shell_is_new_is_still_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let herdr = dev_herdr();
        // Pending resume at the handoff, so its shell and Claude are the new server's.
        let lead_pane = herdr.add_tab("w1", "lead-h", Path::new("/tmp"), false);
        herdr.set_shell_pid(&lead_pane, Some(30));
        let herdr = herdr.with_live_agent(Some("lead-h"), Some("sess-lead-h"), &lead_pane);
        let mut procs = shell_under(&herdr, 1, 50);
        procs.add(30, "/bin/bash", SERVER, 150);
        procs.add(31, CLAUDE, 30, 160);
        let record = claimed_by(&mut procs, 31, cwd.path());

        let out = run_startup(&herdr, &procs, record, state.path());

        assert_eq!(
            out,
            format!("alive lead-h {lead_pane} (prompted to re-arm its watch)")
        );
    }

    #[test]
    fn after_a_live_handoff_a_lead_whose_own_shell_cant_be_read_is_prompted() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut herdr = alive_lead_herdr();
        let procs = shell_under(&herdr, 1, 50);
        herdr.fail_shell_pid_of = Some(("w1:p1".into(), 1));

        let out = run_startup(&herdr, &procs, lead("lead-h", cwd.path()), state.path());

        let warning = "can't read its pane's shell, so treating this startup \
                       as a restart for it: herdr pane process-info failed";
        let line = "alive lead-h w1:p1 (prompted to re-arm its watch)";
        assert_eq!(out, format!("warning lead-h: {warning}\n{line}"));
        assert_eq!(
            notes(state.path(), "lead-h"),
            [
                format!("herdr's startup revive: warning: {warning}"),
                format!("herdr's startup revive: {line}"),
            ]
        );
    }
}

#[cfg(test)]
mod watch_argv_tests {
    use super::is_watch;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_loopherd_watch_is_recognised_by_its_argv() {
        assert!(is_watch(&argv(&["loopherd", "watch", "h"])));
        assert!(is_watch(&argv(&["/home/u/.local/bin/loopherd", "watch"])));
        assert!(!is_watch(&argv(&["loopherd", "status"])));
        assert!(!is_watch(&argv(&["sleep", "600"])));
    }

    #[test]
    #[cfg(windows)]
    fn a_loopherd_exe_watch_is_recognised_by_its_windows_argv() {
        assert!(is_watch(&argv(&[
            r"C:\Users\u\.cargo\bin\loopherd.exe",
            "watch",
            "h"
        ])));
        assert!(is_watch(&argv(&["LOOPHERD.EXE", "watch"])));
        assert!(!is_watch(&argv(&[r"C:\tools\loopherd-dev.exe", "watch"])));
        assert!(!is_watch(&argv(&["loopherd.exe", "status"])));
    }

    #[test]
    #[cfg(unix)]
    fn a_loopherd_exe_is_not_a_watch_off_windows() {
        assert!(!is_watch(&argv(&["loopherd.exe", "watch"])));
    }
}
