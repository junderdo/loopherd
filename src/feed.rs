//! `loopherd feed`: fill a herd's free slots from its queue's source (D14).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use crate::authority::ShepherdRecord;
use crate::away::{Away, Wait, waiting_line};
use crate::broker::{ELSEWHERE_WAIT, Elsewhere};
use crate::herd::{
    AddRequest, BadParam, Paths, Planned, Queue, holds_slot, lead_switches, members, queue,
};
use crate::herdr::Herdr;
use crate::host_loop::requests::{Done, Request, Unanswered};
use crate::ledger::{AfterMerge, AgentRecord, Ledger, Outcome, Process};
use crate::lfs_lock::{LockServers, Taking, Wanted};

use crate::private_names;
use crate::process::{Procs, live};
use crate::report::{Body, Entry, Mailboxes};
use crate::retire::retire_and_close;
use crate::sandbox::{self, Guard};
use crate::shell::{posix, posix_path, run_tree_within, snippet};
use crate::spawn::{BLOCKED_EXIT, Checkout, SpawnRequest, validate_name};
use crate::tool_hook::{Pane, Switch, lead_in, needs};
use crate::worktree::{same_dir, worktree_path};

/// Feed's exit code when every error was a malformed source line.
pub const LINE_ERRORS_EXIT: i32 = 4;

pub struct FeedRequest<'a> {
    pub herd: String,
    /// Run the source and the done checks and report; retire and spawn nothing.
    pub dry_run: bool,
    pub ready_timeout: Duration,
    /// How long the source and each done check may run.
    pub command_timeout: Duration,
    /// The pane running loopherd, whose tab retire never closes.
    pub own_pane: Option<String>,
    /// loopherd and its ancestors, which carry a moved member's old pane id.
    pub own_lineage: Vec<Process>,
    /// `$HERDR_SOCKET_PATH`: which herdr `own_pane` is in.
    pub own_socket: Option<PathBuf>,
    /// Where members' mailboxes live, for after_merge's notes and spawn warnings.
    pub mailboxes: &'a dyn Mailboxes,
    /// Where Claude keeps transcripts, to record a retired member's tokens.
    pub claude_dir: Option<PathBuf>,
    /// How long each after_merge command may run.
    pub after_merge_timeout: Duration,
    /// How long to wait for another feed's after_merge to finish.
    pub after_merge_wait: Duration,
    /// This feed's process, recorded on the after_merge it takes on.
    pub owner: Process,
    /// Tells whether another feed's recorded process still runs.
    pub procs: &'a dyn Procs,
    pub paused: &'a dyn crate::authority::Paused,
    pub locks: &'a dyn crate::authority::Locks,
    /// Where an attended member's reap looks for the shepherd to focus.
    pub shepherd: &'a dyn ShepherdRecord,
    /// The lead a broker runs this feed for, which no pane names.
    pub lead: Option<ForLead>,
    /// Whose request this feed is; `None` is the host's own person.
    pub requester: Option<crate::requester::Asker>,
    /// Asked only when the herd's `[worker] sandbox` is on.
    pub sandbox: crate::sandbox::Probe,
    /// Where a card's Git LFS locks are taken (D299).
    pub lfs: &'a dyn crate::lfs_lock::LockServers,
    /// How feed reaches the hosts of the herd's members on other machines;
    /// `None` leaves those members alone.
    pub elsewhere: Option<&'a dyn Elsewhere>,
    /// Where each name is reserved before it spawns, so no other machine's
    /// feed starts the same task; `None` spawns unreserved.
    pub reserve: Option<&'a dyn Reserve>,
}

/// Reserves a member name for this machine through its herd's authority (D369 item 1).
pub trait Reserve {
    /// Reserves `member`, fed for the task `card`, and says who checked the name.
    fn reserve(&self, herd: &str, member: &str, card: &str) -> Result<(Reserved, CheckedBy)>;

    /// As [`Reserve::reserve`], for a later name of a feed that had one
    /// [`CheckedBy::Here`] for `why`: it isn't sent through the authority, as a
    /// host that can't answer may take minutes again while the feed holds its lock.
    fn reserve_unasked(
        &self,
        herd: &str,
        member: &str,
        card: &str,
        _why: &str,
    ) -> Result<(Reserved, CheckedBy)> {
        self.reserve(herd, member, card)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CheckedBy {
    Authority,
    /// This machine, in the log of the authority it serves, which is down (D410).
    OwnLog,
    /// This machine, in its records of a herd it publishes, and why not
    /// through the authority (D508 item 16).
    Here(String),
}

impl CheckedBy {
    /// What a feed says once, when it wasn't the authority.
    fn warning(&self) -> Option<String> {
        match self {
            CheckedBy::Authority => None,
            CheckedBy::OwnLog => Some(AUTHORITY_DOWN.into()),
            CheckedBy::Here(why) => Some(format!(
                "warning: names were checked on this machine, as {}",
                private_names::quoted(why)
            )),
        }
    }
}

const AUTHORITY_DOWN: &str = "warning: the authority is down, so names were checked in this \
                              machine's own log; start `loopherd authority serve`";

#[derive(Debug, PartialEq)]
pub enum Reserved {
    Granted,
    /// Who holds the name, by an unretired member or a reservation, and how to
    /// free one that looks abandoned.
    HeldBy(String),
}

/// A lead, with the herd its launch record names.
#[derive(Debug, Clone)]
pub struct ForLead {
    pub name: String,
    pub herd: String,
    /// It runs on another machine, which keeps its launch record and sent its request here.
    pub elsewhere: bool,
}

/// One line per task, then a summary, and the exit code.
#[derive(Debug)]
pub struct Fed {
    pub lines: Vec<String>,
    pub code: i32,
    /// For [`run_after_merge`].
    pending: Option<Pending>,
    /// The summary line's place in `lines` and its counts, which sends to other hosts update.
    tally: Option<Tally>,
}

/// What one feed has yet to send to other hosts. Its caller holds it, so a
/// feed that fails still leaves its notes for [`abandon`] to send.
#[derive(Debug, Default)]
pub struct Unsent {
    queue: Vec<Deferred>,
    /// Hosts that left a request of this feed unanswered, which it sends nothing more.
    silent: HashSet<String>,
    /// Whether this feed started a worker, which each reap tells its host.
    spawned: bool,
}

/// A request feed leaves for another host, sent once feed's lock is released.
#[derive(Debug)]
enum Deferred {
    /// Retires a finished member there; its answer replaces `lines[line]`.
    Reap {
        line: usize,
        herd: String,
        host: String,
        name: String,
        created: String,
        outcome: Outcome,
    },
    Note {
        herd: String,
        host: String,
        name: String,
        created: String,
        text: String,
    },
    /// Records in the herd's log that a step for `name` waits for its host, or with `None` that none does.
    Wait {
        herd: String,
        name: String,
        wait: Option<Wait>,
    },
}

#[derive(Debug)]
struct Tally {
    line: usize,
    retired: usize,
    added: usize,
    skipped: usize,
    errors: usize,
}

/// Retires members whose done check passes, then spawns a member per task
/// until the herd's slots are full. A paused herd only retires; its source
/// isn't run. after_merge due for merged members is left in the result for
/// [`run_after_merge`], paused or not.
///
/// Fails, changing nothing, if the source fails, herdr is unreachable or the
/// herd's repo is a member's clone, whose files the queue's commands would run.
/// What it has for other hosts is left in `unsent`, even when it fails later.
/// A dry run calls herdr only to count waiting members, when `max_waiting` is set.
pub fn feed(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    paths: &Paths,
    req: &FeedRequest,
    inherited_workspace: Option<&str>,
    unsent: &mut Unsent,
) -> Result<Fed> {
    let queue = queue(paths, &req.herd)?;
    crate::spawn::refuse_clone_as_herd_repo(ledger, &queue.repo).context("repo")?;
    if !req.dry_run {
        herdr.workspaces().context("herdr")?;
    }
    let mut lines = vec![];
    let reading = req.paused.read(&req.herd);
    if let Some(pause) = reading.pause() {
        lines.extend(reading.warning(&req.herd));
        let reaped = reap(herdr, ledger, paths, &queue, req, &mut lines, unsent)?;
        lines.extend(ask_if_drained(ledger, paths, &queue, req));
        lines.push(format!(
            "{} paused {}: spawned nothing",
            req.herd,
            pause.when()
        ));
        let code = if reaped.errors > 0 { 1 } else { 0 };
        let pending = pending(&queue, reaped.after_merge);
        return Ok(Fed {
            lines,
            code,
            pending,
            tally: None,
        });
    }
    let (output, notes) = run_source(&queue, req.command_timeout).context("source")?;
    if req.dry_run {
        lines
            .extend((notes.lines()).map(|note| format!("source: {}", private_names::quoted(note))));
    }
    let reaped = reap(herdr, ledger, paths, &queue, req, &mut lines, unsent)?;
    let mut errors = reaped.errors;
    let pending = pending(&queue, reaped.after_merge);

    let held = members(ledger, &req.herd)?;
    let held = if req.dry_run {
        held.saturating_sub(reaped.freed)
    } else {
        held
    };
    let held_back = lead_hold(herdr, ledger, req, &queue, &reaped.retiring, &mut lines)?;
    let mut free = queue.max.saturating_sub(held);
    let mut taken = taken(ledger.entries().context("ledger")?);

    let waits = crate::lock_wait::LockWaits::of(paths, &req.herd);
    let probed = std::cell::OnceCell::new();
    let asker = (req.requester.clone())
        .unwrap_or_else(|| crate::requester::Asker::host(paths.config_dir()));
    let (mut added, mut skipped, mut line_errors) = (0, 0, 0);
    let mut code = 0;
    let mut said_down = false;
    let mut unasked: Option<String> = None;
    for task in output.lines().map(str::trim) {
        if task.is_empty() || task.starts_with('#') {
            continue;
        }
        // The source's own words, but for the lines below that need them as they are.
        let shown = private_names::quoted(task);
        let (template, params) = match task_params(&queue, task) {
            Ok(p) => p,
            Err(e) => {
                lines.push(format!("error: {shown}: {e:#}"));
                errors += 1;
                line_errors += 1;
                continue;
            }
        };
        if held_back {
            continue;
        }
        let card_params = params.clone();
        let spawn_req = match task_request(
            paths,
            &req.herd,
            req.ready_timeout,
            req.sandbox,
            template,
            params,
        ) {
            Ok(r) => r,
            Err(e) => {
                lines.push(format!("error: {shown}: {e:#}"));
                errors += 1;
                continue;
            }
        };
        let name = spawn_req.name.clone();
        if !taken.insert(name.clone()) {
            lines.push(format!("skipped: exists {}", private_names::member(&name)));
            skipped += 1;
            continue;
        }
        private_names::own_member(&name);
        if free == 0 {
            lines.push(format!("skipped: no slot {name}"));
            skipped += 1;
            continue;
        }
        if let Err(e) = ledger.refuse_mixed_runs(&name, Some(&req.herd)) {
            if !e.is::<crate::ledger::MixedRuns>() {
                return Err(e.context("ledger"));
            }
            lines.push(format!("skipped: {e}"));
            skipped += 1;
            continue;
        }
        if let Some(lead) = &req.lead {
            let guard = crate::sandbox::Guard::new(paths.clone(), Some(lead.name.clone()));
            let refusal = guard
                .spawn_refusal(&spawn_req, &*ledger)
                .and_then(|why| match why {
                    Some(why) => Err(anyhow::anyhow!("refused: {why}")),
                    None => Ok(()),
                });
            if let Err(e) = refusal {
                lines.push(format!("error: {shown}: {e:#}"));
                errors += 1;
                continue;
            }
        }
        if let Some((worktree, user)) = worktree_in_use(&*ledger, &spawn_req, &reaped.retiring)? {
            lines.push(format!(
                "skipped: {name}'s worktree {} is in use by {}",
                private_names::path(&worktree),
                private_names::member(&user)
            ));
            skipped += 1;
            continue;
        }
        match waits.get(&name) {
            Ok(Some(wait)) => {
                lines.push(format!("skipped: {name} waits on a lock: {}", wait.held()));
                skipped += 1;
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                lines.push(format!("error: {shown}: lock waits: {e:#}"));
                errors += 1;
                continue;
            }
        }
        let wanted = match wanted_locks(&queue, req, template, &card_params, &name) {
            Ok(Ok(wanted)) => wanted,
            Ok(Err(why)) => {
                lines.push(format!("warning: {shown}: {why}; skipped"));
                skipped += 1;
                continue;
            }
            Err(e) => {
                lines.push(format!("error: {shown}: locks: {e:#}"));
                errors += 1;
                continue;
            }
        };
        free -= 1;
        let probe = || {
            probed
                .get_or_init(|| (req.sandbox)(&spawn_req.repo))
                .clone()
        };
        if req.dry_run {
            match crate::worker_sandbox::refusal(paths, &spawn_req, &probe) {
                Ok(None) => {
                    let locking = match wanted.is_empty() {
                        true => String::new(),
                        false => format!(", locking {}", wanted.join(", ")),
                    };
                    lines.push(format!("would add {name} (template {template}){locking}"));
                    added += 1;
                }
                Ok(Some(why)) => {
                    lines.push(format!("would not start: {shown}: {why}"));
                    errors += 1;
                    free += 1;
                }
                Err(e) => {
                    lines.push(format!("error: {shown}: {e:#}; stopping"));
                    errors += 1;
                    code = 1;
                    break;
                }
            }
            continue;
        }
        if let Some(reserve) = req.reserve {
            let answer = match &unasked {
                Some(why) => reserve.reserve_unasked(&req.herd, &name, task, why),
                None => reserve.reserve(&req.herd, &name, task),
            };
            if let Ok((_, CheckedBy::Here(why))) = &answer {
                unasked = Some(why.clone());
            }
            let checked_here = answer.as_ref().ok().and_then(|(_, by)| by.warning());
            if let Some(warning) = checked_here.filter(|_| !said_down) {
                lines.push(warning);
                said_down = true;
            }
            match answer {
                Ok((Reserved::Granted, _)) => {}
                Ok((Reserved::HeldBy(host), _)) => {
                    private_names::public(&host);
                    lines.push(format!("skipped {name}: reserved by {host}"));
                    skipped += 1;
                    free += 1;
                    continue;
                }
                Err(e) => {
                    lines.push(format!("error: {shown}: reserve {name}: {e:#}; stopping"));
                    errors += 1;
                    code = 1;
                    break;
                }
            }
        }
        let locked = match take_locks(req, paths, &queue, &wanted, &name) {
            Ok(Taking::Taken(locked)) => locked,
            Ok(Taking::Refused(refusal)) => {
                lines.push(format!("skipped: {name} waits on a lock: {refusal}"));
                if let Err(e) = waits.wait(&name, None, &refusal, SystemTime::now()) {
                    lines.push(format!("warning: {name}: record its lock wait: {e:#}"));
                }
                lines.extend(
                    refusal
                        .kept
                        .iter()
                        .map(|k| format!("warning: {name}: kept {k}")),
                );
                skipped += 1;
                free += 1;
                continue;
            }
            Err(e) => {
                lines.push(take_failed(&shown, &e));
                errors += 1;
                free += 1;
                continue;
            }
        };
        if !wanted.is_empty() {
            lines.push(format!("locked for {name}: {}", wanted.join(", ")));
        }
        let started = crate::worker_sandbox::spawn(
            herdr,
            ledger,
            req.mailboxes,
            paths,
            &spawn_req.asked_by(&asker),
            inherited_workspace,
            &probe,
        );
        if started.is_err() && !runs(&*ledger, &name) {
            release_unstarted(req, paths, &queue, &name, &locked, &mut lines);
        }
        match started {
            Ok((spawned, sandbox_warnings)) => {
                lines.push(format!("added {name}"));
                lines.extend(
                    sandbox_warnings
                        .iter()
                        .chain(&spawned.warnings())
                        .map(|w| format!("warning: {name}: {w}")),
                );
                added += 1;
                if let Some(unconfirmed) = &spawned.unconfirmed {
                    lines.push(format!("error: {name}: {}; stopping", unconfirmed.why()));
                    errors += 1;
                    code = 1;
                    break;
                }
                if spawned.blocked {
                    lines.push(format!(
                        "blocked: answer it in pane {}, then run loopherd prompt {name}; stopping",
                        spawned.pane_id
                    ));
                    code = BLOCKED_EXIT;
                    break;
                }
            }
            Err(e)
                if e.downcast_ref::<crate::worker_sandbox::NotStarted>()
                    .is_some()
                    || e.downcast_ref::<crate::trust::Untrusted>().is_some() =>
            {
                let why = shown_why(&spawn_req, &e.root_cause().to_string());
                lines.push(format!("not started: {shown}: {why}"));
                errors += 1;
                free += 1;
            }
            Err(e) => {
                let why = shown_why(&spawn_req, &format!("{e:#}"));
                lines.push(format!("error: {shown}: {why}; stopping"));
                errors += 1;
                code = 1;
                break;
            }
        }
    }
    lines.extend(ask_if_drained(ledger, paths, &queue, req));
    let tally = Tally {
        line: lines.len(),
        retired: reaped.retired,
        added,
        skipped,
        errors,
    };
    lines.push(summary(req, &tally));
    if code == 0 && errors > 0 {
        code = if errors == line_errors {
            LINE_ERRORS_EXIT
        } else {
            1
        };
    }
    Ok(Fed {
        lines,
        code,
        pending,
        tally: Some(tally),
    })
}

/// The worktree `req` would start in and the open member here already using it,
/// if any; `retiring` are the members a dry run would have retired by now.
fn worktree_in_use(
    ledger: &dyn Ledger,
    req: &SpawnRequest,
    retiring: &[String],
) -> Result<Option<(PathBuf, String)>> {
    Ok(user_of_worktree(&worktree_users(ledger, retiring)?, req))
}

/// Each worktree an open member here uses, with the member's name, but those
/// of `retiring`.
fn worktree_users(ledger: &dyn Ledger, retiring: &[String]) -> Result<Vec<(PathBuf, String)>> {
    let entries = ledger.entries().context("ledger")?;
    Ok(entries
        .into_values()
        .filter(|member| {
            !member.retired
                && !retiring.contains(&member.name)
                && member.hosted_elsewhere(ledger.host()).is_none()
        })
        .filter_map(|member| Some((member.worktree?, member.name)))
        .collect())
}

/// The worktree `req` would start in and which of `users` is in it, if any.
fn user_of_worktree(users: &[(PathBuf, String)], req: &SpawnRequest) -> Option<(PathBuf, String)> {
    if users.is_empty() {
        return None;
    }
    // A worktree that can't be planned fails the spawn itself, which says why.
    let worktree = req.planned_worktree().ok()??;
    let (_, user) = users.iter().find(|(used, _)| same_dir(used, &worktree))?;
    Some((worktree, user.clone()))
}

/// Asks about the failed unlocks this feed leaves in a herd with no open worker.
fn ask_if_drained(
    ledger: &dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    req: &FeedRequest,
) -> Vec<String> {
    if req.dry_run {
        return vec![];
    }
    crate::lfs_lock::ask_if_drained(
        req.lfs,
        &paths.state,
        req.mailboxes,
        ledger,
        &queue.repo,
        &req.herd,
    )
}

fn summary(req: &FeedRequest, tally: &Tally) -> String {
    let (retire_verb, add_verb) = match req.dry_run {
        true => ("would retire", "would add"),
        false => ("retired", "added"),
    };
    let Tally {
        retired,
        added,
        skipped,
        errors,
        ..
    } = tally;
    format!(
        "{}: {retired} {retire_verb}, {added} {add_verb}, {skipped} skipped, {errors} error{}",
        req.herd,
        if *errors == 1 { "" } else { "s" }
    )
}

/// Sends what feed left in `unsent` for other hosts, after feed's lock is
/// released, so a host slow to answer holds up only this feed's own broker.
/// A reap's answer takes its place in `fed.lines` and counts in the summary.
pub fn send_elsewhere(req: &FeedRequest, fed: &mut Fed, unsent: &mut Unsent) {
    unsent.spawned = fed.tally.as_ref().is_some_and(|tally| tally.added > 0);
    let (retired, errors) = unsent.send_all(req, &mut fed.lines);
    if let Some(tally) = &mut fed.tally
        && retired + errors > 0
    {
        tally.retired += retired;
        tally.errors += errors;
        fed.lines[tally.line] = summary(req, tally);
    }
    if errors > 0 && matches!(fed.code, 0 | LINE_ERRORS_EXIT) {
        fed.code = 1;
    }
}

impl Unsent {
    /// Sends everything queued, a line per reap in its place in `lines` and a
    /// warning appended per note unsent. Returns how many members were
    /// retired, and how many reaps their hosts refused.
    fn send_all(&mut self, req: &FeedRequest, lines: &mut Vec<String>) -> (usize, usize) {
        let (mut retired, mut errors) = (0, 0);
        let mut warnings = vec![];
        for deferred in std::mem::take(&mut self.queue) {
            match deferred {
                Deferred::Reap {
                    line,
                    herd,
                    host,
                    name,
                    created,
                    outcome,
                } => {
                    let request = Request::Reap {
                        member: name.clone(),
                        created: Some(created),
                        outcome,
                        spawned: self.spawned,
                    };
                    let retry = |why: &str| {
                        format!(
                            "warning: retire {name} on {host}: {why}; the next feed tries again"
                        )
                    };
                    lines[line] = match self.send(req, &herd, &host, &request) {
                        Ok(done) if done.code == 0 => {
                            retired += 1;
                            done.message
                        }
                        Ok(done) if done.unreached => retry(&done.message),
                        Ok(done) => {
                            errors += 1;
                            format!("error: retire {name} on {host}: {}", done.message)
                        }
                        Err(e) => retry(&format!("{e:#}")),
                    };
                }
                Deferred::Note {
                    herd,
                    host,
                    name,
                    created,
                    text,
                } => {
                    let request = Request::Note {
                        member: name.clone(),
                        created: Some(created),
                        text,
                    };
                    let why = match self.send(req, &herd, &host, &request) {
                        Ok(done) if done.code == 0 => continue,
                        Ok(done) => done.message,
                        Err(e) => format!("{e:#}"),
                    };
                    warnings.push(format!(
                        "warning: note to {name}'s mailbox on {host}: {why}"
                    ));
                }
                Deferred::Wait { herd, name, wait } => {
                    let recorded = req
                        .elsewhere
                        .map_or(Ok(()), |e| e.set_waiting(&herd, &name, wait.as_ref()));
                    if let Err(e) = recorded {
                        warnings.push(format!("warning: record what waits for {name}: {e:#}"));
                    }
                }
            }
        }
        lines.extend(warnings);
        (retired, errors)
    }

    fn send(
        &mut self,
        req: &FeedRequest,
        herd: &str,
        host: &str,
        request: &Request,
    ) -> Result<Done> {
        if self.silent.contains(host) {
            bail!("not sent, as {host} left an earlier request of this feed unanswered");
        }
        let elsewhere = req
            .elsewhere
            .ok_or_else(|| anyhow!("this feed doesn't reach {host}"))?;
        let sent = elsewhere.send(herd, host, request, ELSEWHERE_WAIT);
        if let Err(e) = &sent
            && e.downcast_ref::<Unanswered>().is_some()
        {
            self.silent.insert(host.into());
        }
        sent
    }
}

/// The lockable paths the card of the task `params` for `template` names,
/// sorted; none when the template has no `locks` command. A card whose
/// `locks:` line is malformed or names nothing lockable is `Err` with why.
fn wanted_locks(
    queue: &Queue,
    req: &FeedRequest,
    template: &str,
    params: &[String],
    name: &str,
) -> Result<std::result::Result<Vec<String>, String>> {
    let Some(card) = queue.locks.get(template) else {
        return Ok(Ok(vec![]));
    };
    let names = queue
        .templates
        .get(template)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let command = card.render(names, params, &req.herd, name)?;
    // The params are the source's own words.
    let params: Vec<String> = (params.iter())
        .map(|param| private_names::quoted(param).into_owned())
        .collect();
    let shown = card.render(names, &params, &req.herd, name)?;
    let (text, _) = run_shown_as(&shown, &command, &queue.repo, req.command_timeout)?;
    match crate::lfs_lock::wanted_in(&text, &queue.repo) {
        Ok(Wanted::Nothing) => Ok(Ok(vec![])),
        Ok(Wanted::Paths(paths)) => Ok(Ok(paths)),
        Err(e) if e.downcast_ref::<crate::lfs_lock::Malformed>().is_some() => {
            Ok(Err(e.to_string()))
        }
        Err(e) if e.downcast_ref::<crate::lfs_lock::Unlockable>().is_some() => {
            Ok(Err(e.to_string()))
        }
        Err(e) => Err(e),
    }
}

/// Takes `wanted` for member `name` before it starts; nothing wanted asks no server.
fn take_locks(
    req: &FeedRequest,
    paths: &Paths,
    queue: &Queue,
    wanted: &[String],
    name: &str,
) -> Result<Taking> {
    if wanted.is_empty() {
        return Ok(Taking::Taken(vec![]));
    }
    let taker = crate::lfs_lock::Taker {
        herd: &req.herd,
        member: name,
    };
    let server = req.lfs.at(&queue.repo);
    crate::lfs_lock::take_all(&*server, &paths.state, wanted, taker, SystemTime::now())
}

fn take_failed(task: &str, error: &anyhow::Error) -> String {
    let next = match error.is::<crate::lfs_lock::Busy>() {
        true => "; the card is retried next feed",
        false => "",
    };
    format!("error: {task}: locks: {error:#}{next}")
}

/// Whether the ledger records `name` unretired, as a spawn that failed after
/// its member started leaves it. An unreadable ledger counts as yes, so its
/// locks are kept.
fn runs(ledger: &dyn Ledger, name: &str) -> bool {
    ledger.entries().map_or(true, |entries| {
        entries.get(name).is_some_and(|r| !r.retired)
    })
}

/// Releases the locks taken for `name`, whose member didn't start.
fn release_unstarted(
    req: &FeedRequest,
    paths: &Paths,
    queue: &Queue,
    name: &str,
    locked: &[crate::lfs_lock::Held],
    lines: &mut Vec<String>,
) {
    if locked.is_empty() {
        return;
    }
    let server = req.lfs.at(&queue.repo);
    match crate::lfs_lock::release(&*server, &paths.state, locked) {
        Ok(kept) => lines.extend(kept.iter().map(|k| format!("warning: {name}: kept {k}"))),
        Err(e) => lines.push(format!("warning: {name}: release its locks: {e:#}")),
    }
}

/// Whether `[queue] max_waiting` members wait on the lead, or herdr's agent
/// list can't say, holding spawns. Pushes the held line when they do.
fn lead_hold(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    req: &FeedRequest,
    queue: &Queue,
    leaving: &[String],
    lines: &mut Vec<String>,
) -> Result<bool> {
    let Some(max_waiting) = queue.max_waiting else {
        return Ok(false);
    };
    let (wait, problem) = crate::status::lead_wait_of(
        herdr,
        ledger,
        req.mailboxes,
        SystemTime::now(),
        &req.herd,
        leaving,
        max_waiting,
    )?;
    lines.extend(problem);
    let waiting = match wait {
        Some(wait) if wait.waiting < max_waiting => return Ok(false),
        Some(wait) => wait.waiting.to_string(),
        None => "unknown, herdr's agent list is unreadable".to_string(),
    };
    lines.push(format!(
        "held spawns: waiting on lead: {waiting}, max_waiting: {max_waiting}"
    ));
    Ok(true)
}

/// Names a task may not spawn: every ledger entry but a released one.
fn taken(entries: BTreeMap<String, AgentRecord>) -> HashSet<String> {
    entries
        .into_values()
        .filter(|r| r.released_at.is_none())
        .map(|r| r.name)
        .collect()
}

fn pending(queue: &Queue, members: Vec<AgentRecord>) -> Option<Pending> {
    (!members.is_empty()).then(|| Pending {
        repo: queue.repo.clone(),
        commands: queue.after_merge.clone(),
        members,
    })
}

/// What feed would do with a source's tasks that have no member, as
/// `feed --dry-run` plans them before its worker sandbox refusals. A task
/// feed would error on is left out.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Claimable {
    /// The names it would spawn now, while slots are free.
    pub names: Vec<String>,
    /// How many it would spawn with no cap on slots.
    pub count: usize,
    /// The names it skips while an open member is in their worktree.
    pub held: Vec<String>,
}

/// What feed would do with `tasks`, the source's output, `retiring` being
/// the members it would retire first, as their done check passes.
pub fn claimable(
    ledger: &dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    herd: &str,
    retiring: &[String],
    tasks: &str,
) -> Result<Claimable> {
    let entries = ledger.entries().context("ledger")?;
    let freed = (retiring.iter())
        .filter(|name| entries.get(*name).is_some_and(holds_slot))
        .count();
    let free = queue
        .max
        .saturating_sub(members(ledger, herd)?.saturating_sub(freed));
    let any = usize::MAX;
    let allowed = &mut |_: &SpawnRequest| Ok(false);
    let (mut names, held) = unclaimed(ledger, paths, queue, herd, tasks, any, retiring, allowed)?;
    let count = names.len();
    names.truncate(free);
    Ok(Claimable { names, count, held })
}

/// The names of [`Claimable`], split by feed's worker sandbox refusals.
#[derive(Debug, Default)]
pub struct Startable {
    pub names: Vec<String>,
    /// Why feed would start none of the others, one per task.
    pub refusals: Vec<String>,
}

/// The names feed would start now from `tasks`, and why its worker sandbox
/// would refuse others. `probe` is asked once, and only by a sandboxed herd.
pub fn startable(
    ledger: &dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    herd: &str,
    tasks: &str,
    probe: sandbox::Probe,
) -> Result<Startable> {
    let free = queue.max.saturating_sub(members(ledger, herd)?);
    let probed = std::cell::OnceCell::new();
    let probe = || probed.get_or_init(|| probe(&queue.repo)).clone();
    let mut refusals = vec![];
    let mut refused = |request: &SpawnRequest| {
        let refusal = crate::worker_sandbox::refusal(paths, request, &probe)?;
        let refused = refusal.is_some();
        refusals.extend(refusal);
        Ok(refused)
    };
    let (names, _) = unclaimed(ledger, paths, queue, herd, tasks, free, &[], &mut refused)?;
    Ok(Startable { names, refusals })
}

/// Up to `limit` names of tasks in `tasks` with no member and no wait on a
/// lock, leaving out those `refused` says yes to; then the names left out as
/// an open member not of `retiring` is in their worktree. Unreadable lock
/// waits count as none; a watch warns of them.
#[allow(clippy::too_many_arguments)]
fn unclaimed(
    ledger: &dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    herd: &str,
    tasks: &str,
    limit: usize,
    retiring: &[String],
    refused: &mut dyn FnMut(&SpawnRequest) -> Result<bool>,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut taken = taken(ledger.entries().context("ledger")?);
    let waits = crate::lock_wait::LockWaits::of(paths, herd).all();
    taken.extend(waits.unwrap_or_default().into_iter().map(|w| w.name));
    let users = worktree_users(ledger, retiring)?;
    let (mut names, mut held) = (vec![], vec![]);
    for task in tasks.lines().map(str::trim) {
        if names.len() == limit {
            break;
        }
        if task.is_empty() || task.starts_with('#') {
            continue;
        }
        let Ok(request) = planned(paths, queue, herd, task) else {
            continue;
        };
        if !taken.insert(request.name.clone()) {
            continue;
        }
        if user_of_worktree(&users, &request).is_some() {
            held.push(request.name.clone());
        } else if !refused(&request)? {
            names.push(request.name.clone());
        }
    }
    Ok((names, held))
}

/// The members the source's tasks would start, running or not.
#[derive(Debug, Default)]
pub struct Listed {
    pub names: BTreeSet<String>,
    /// Whether a task's member name couldn't be resolved, as when the herd
    /// file can't be read for a moment, or breaks the name rule, so `names`
    /// may lack a listed one.
    pub unresolved: bool,
    /// Each task whose member name breaks the name rule, with feed's error for it.
    pub misnamed: BTreeMap<String, String>,
}

/// The member each task in `tasks` would start. A task the queue itself
/// refuses, such as one with a param too many, starts none.
pub fn listed(paths: &Paths, queue: &Queue, herd: &str, tasks: &str) -> Listed {
    let mut listed = Listed::default();
    for task in tasks.lines().map(str::trim) {
        if task.is_empty() || task.starts_with('#') || task_params(queue, task).is_err() {
            continue;
        }
        match planned(paths, queue, herd, task) {
            Ok(request) => {
                listed.names.insert(request.name.clone());
            }
            Err(e) => {
                listed.unresolved = true;
                if e.is::<BadName>() {
                    listed.misnamed.insert(task.into(), format!("{e:#}"));
                }
            }
        }
    }
    listed
}

/// The request that would start `task`'s member, for reading, not spawning.
fn planned(paths: &Paths, queue: &Queue, herd: &str, task: &str) -> Result<Planned> {
    let (template, params) = task_params(queue, task)?;
    let blocked = |_: &Path| Ok(crate::sandbox::Sockets::Blocked);
    task_request(paths, herd, Duration::ZERO, blocked, template, params)
}

struct Reaped {
    retired: usize,
    /// Of those, the slots a dry run counts as freed.
    freed: usize,
    /// Of those, the members a dry run says it would retire.
    retiring: Vec<String>,
    errors: usize,
    /// Members whose after_merge is recorded as run, to run once feed's lock is released.
    after_merge: Vec<AgentRecord>,
}

/// Runs each active member's checks, one line per member to `lines`. In a
/// herd with after_merge its merged check runs first; when that passes, or
/// names a PR after_merge hasn't run for, its after_merge is queued and its done check waits for the next
/// feed, so a watch sees the note before it retires. The rest are retired
/// and closed when their done check passes: as merged when their merged
/// check passed then or earlier, else as closed (D92).
fn reap(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    req: &FeedRequest,
    lines: &mut Vec<String>,
    unsent: &mut Unsent,
) -> Result<Reaped> {
    if !req.dry_run
        && let Err(e) = crate::trust::Trust::of(paths).forget_gone()
    {
        lines.push(format!(
            "warning: Claude's trust in gone clones is left: {e:#}"
        ));
    }
    let mut reaped = Reaped {
        retired: 0,
        freed: 0,
        retiring: vec![],
        errors: 0,
        after_merge: vec![],
    };
    let caller = match &req.lead {
        Some(lead) => Some(lead.name.clone()),
        None => sandbox::calling_lead(paths, &*ledger, req.procs, req.owner.pid)?,
    };
    let guard = Guard::new(paths.clone(), caller);
    if !req.dry_run {
        lines.extend(crate::lfs_lock::retry_herd(
            req.lfs,
            &paths.state,
            req.mailboxes,
            &queue.repo,
            &req.herd,
        ));
    }
    let mut held_back = None;
    if !queue.after_merge.is_empty() {
        for template in queue.templates.keys() {
            if !queue.merged.contains_key(template) {
                lines.push(format!(
                    "warning: template {template} has no merged check, so after_merge never runs for its members"
                ));
            }
        }
        held_back = gate(ledger, paths, req, &queue.after_merge)?;
    }
    // Taken before the live members are reaped, so one retired below waits for the next feed.
    let late = late_merge_candidates(ledger, paths, queue, req)?;
    let here = ledger.host().map(str::to_string);
    let mut away = None;
    let members: Vec<AgentRecord> = ledger.entries().context("ledger")?.into_values().collect();
    let in_herd = |e: &&AgentRecord| !e.retired && e.herd.as_deref() == Some(&req.herd);
    let leads_elsewhere = crate::ledger::leads_elsewhere(&members, &req.herd, here.as_deref());
    for member in members.iter().filter(in_herd).filter(|e| !e.is_lead()) {
        let name = &member.name;
        let host = member.hosted_elsewhere(here.as_deref()).map(str::to_string);
        let reach = match (&host, req.elsewhere) {
            (None, _) => None,
            (Some(host), Some(_)) => match leads_elsewhere.get(host.as_str()) {
                Some(lead) => {
                    lines.push(format!("left {name}: {lead} reaps it on {host}"));
                    continue;
                }
                None => Some(host.as_str()),
            },
            // Each host reaps its own members; a joined machine reaches no other host.
            (Some(_), None) if ledger.joined() => continue,
            (Some(host), None) => {
                lines.push(format!(
                    "left {name}: it runs on {host}, which this feed doesn't reach"
                ));
                continue;
            }
        };
        if let Some(host) = reach {
            let away = read_away(&mut away, req, lines);
            if !req.dry_run
                && away.disconnected_since(host).is_none()
                && away.waiting(name).is_some()
            {
                unsent.queue.push(Deferred::Wait {
                    herd: req.herd.clone(),
                    name: name.clone(),
                    wait: None,
                });
            }
        }
        if member.may_be_lead() {
            lines.push(format!(
                "{name}: left alone, its role is from another loopherd version"
            ));
            continue;
        }
        if let Some(AfterMerge::Pending { owner }) = member.after_merge {
            if live(req.procs, Some(owner)).is_some() {
                lines.push(format!("after_merge {name}: running in feed {}", owner.pid));
            } else {
                let why = "the feed running it exited before noting an outcome";
                interrupted(ledger, req, member, owner, why, lines, unsent)?;
            }
            continue;
        }
        if let Some(AfterMerge::Unknown(_)) = member.after_merge {
            lines.push(format!(
                "after_merge {name}: left alone, its state is from another loopherd version"
            ));
            continue;
        }
        let template = member.template.as_deref();
        let merged = template
            .and_then(|t| queue.merged.get(t))
            .filter(|_| !queue.after_merge.is_empty());
        let done = template.and_then(|t| queue.done.get(t));
        if merged.is_none() && done.is_none() {
            continue;
        }
        let Some(params) = &member.params else {
            lines.push(format!(
                "warning: {name} has no recorded params; skipping its checks"
            ));
            continue;
        };
        if let Some(check) = merged {
            let found = match check.render(member, params) {
                Ok(command) => run_merged_check(&command, &queue.repo, req.command_timeout),
                Err(e) => Err(format!("{e:#}")),
            };
            match MergeState::of(member, found) {
                MergeState::Settled => {}
                MergeState::FirstNamed(prs) => {
                    if !req.dry_run {
                        lines.push(format!(
                            "after_merge {name}: counted as run for {}",
                            listed_prs(&prs)
                        ));
                        update_run(ledger, member, &mut |r| r.merged_prs = prs.clone())
                            .context("ledger")?;
                    }
                }
                MergeState::Unread(why) => {
                    lines.push(unread_merges(member, &why));
                    continue;
                }
                MergeState::Due(prs) => {
                    if let Some(host) = reach {
                        let away = read_away(&mut away, req, lines);
                        if waits(away, req, name, host, "after_merge", lines, unsent) {
                            continue;
                        }
                    }
                    // A member's host records its locks, so its reap frees them there.
                    // Locks held at a later merge may be for a PR still open.
                    if !req.dry_run && reach.is_none() && member.after_merge.is_none() {
                        let merged = &Outcome::Merged;
                        lines.extend(free_locks(req.lfs, paths, req.mailboxes, member, merged));
                    }
                    if after_merge(ledger, queue, req, member, &prs, &held_back, lines, unsent)? {
                        reaped.after_merge.push(member.clone());
                    }
                    continue;
                }
            }
        }
        let Some(check) = done else {
            continue;
        };
        let finished = match check.render(member, params) {
            Ok(command) => run_check(&command, &queue.repo, req.command_timeout),
            Err(e) => Err(format!("{e:#}")),
        };
        match finished {
            Ok(false) => lines.push(format!("still open {name}")),
            Err(why) => lines.push(format!("warning: check failed {name}: {why}")),
            Ok(true) if req.dry_run => {
                lines.push(format!("would retire {name}"));
                reaped.retired += 1;
                // A member elsewhere holds no slot here, and stays until its host's member_set.
                if reach.is_none() {
                    reaped.freed += usize::from(holds_slot(member));
                    reaped.retiring.push(name.clone());
                }
            }
            Ok(true) => {
                let outcome = if member.after_merge.is_some() {
                    if let Some(check) = merged.filter(|_| !member.merged_prs.is_empty()) {
                        let found = match check.render(member, params) {
                            Ok(command) => {
                                run_merged_check(&command, &queue.repo, req.command_timeout)
                            }
                            Err(e) => Err(format!("{e:#}")),
                        };
                        match MergeState::of(member, found) {
                            MergeState::Settled | MergeState::FirstNamed(_) => {}
                            MergeState::Unread(why) => {
                                lines.push(unread_merges(member, &why));
                                continue;
                            }
                            MergeState::Due(_) => {
                                lines.push(kept_for_after_merge(name));
                                continue;
                            }
                        }
                    }
                    Outcome::Merged
                } else {
                    let check = template.and_then(|t| queue.merged.get(t));
                    let passed = check.map(|check| match check.render(member, params) {
                        Ok(command) => run_check(&command, &queue.repo, req.command_timeout),
                        Err(e) => Err(format!("{e:#}")),
                    });
                    match passed {
                        Some(Ok(true)) => Outcome::Merged,
                        Some(Err(why)) => {
                            lines.push(format!(
                                "warning: merged check failed {name}: {why}; recording it closed"
                            ));
                            Outcome::Closed
                        }
                        Some(Ok(false)) | None => Outcome::Closed,
                    }
                };
                if outcome == Outcome::Merged && merged.is_some() && member.after_merge.is_none() {
                    lines.push(kept_for_after_merge(name));
                    continue;
                }
                if let Some(host) = reach {
                    let away = read_away(&mut away, req, lines);
                    if waits(away, req, name, host, "retire", lines, unsent) {
                        continue;
                    }
                    unsent.queue.push(Deferred::Reap {
                        line: lines.len(),
                        herd: req.herd.clone(),
                        host: host.into(),
                        name: name.clone(),
                        created: member.created.clone(),
                        outcome,
                    });
                    lines.push(format!("retire {name} on {host}: not sent"));
                    continue;
                }
                let own_pane = req.own_pane.as_deref().map(|id| Pane {
                    id,
                    socket: req.own_socket.as_deref(),
                    lineage: &req.own_lineage,
                });
                let reaping = Reaping {
                    herdr,
                    procs: req.procs,
                    shepherd: req.shepherd,
                    mailboxes: req.mailboxes,
                    claude_dir: req.claude_dir.as_deref(),
                    lfs: req.lfs,
                    paths,
                    guard: &guard,
                    own_pane,
                };
                let mut out = vec![];
                let (retired, freed) = retire_finished(&reaping, ledger, member, outcome, &mut out);
                match retired {
                    Ok(()) => {
                        lines.push(out.join("; "));
                        reaped.retired += 1;
                    }
                    Err(e) => {
                        out.push(format!("error: {e:#}"));
                        lines.push(format!("error: retire {name}: {}", out.join("; ")));
                        reaped.errors += 1;
                        if is_retired(ledger, name) {
                            reaped.retired += 1;
                        }
                    }
                }
                lines.extend(freed);
            }
        }
    }
    // Runs after live members may be Pending, so it must not fail the feed.
    late_merges(ledger, paths, queue, req, late, lines, unsent);
    Ok(reaped)
}

/// What the herd's log holds of its members' hosts, read the first time a
/// member on another host needs it. One that can't be read holds no host
/// disconnected, so each step is tried as before.
fn read_away<'a>(
    away: &'a mut Option<Away>,
    req: &FeedRequest,
    lines: &mut Vec<String>,
) -> &'a Away {
    away.get_or_insert_with(|| {
        let read = req
            .elsewhere
            .map_or(Ok(Away::default()), |e| e.away(&req.herd));
        read.unwrap_or_else(|e| {
            lines.push(format!("warning: read which hosts are connected: {e:#}"));
            Away::default()
        })
    })
}

/// Whether `step` for `name` waits for `host`, disconnected; if so, says so
/// in `lines` and leaves the wait in `unsent` to record, unless the log holds it.
fn waits(
    away: &Away,
    req: &FeedRequest,
    name: &str,
    host: &str,
    step: &str,
    lines: &mut Vec<String>,
    unsent: &mut Unsent,
) -> bool {
    let Some(since) = away.disconnected_since(host) else {
        return false;
    };
    lines.push(waiting_line(step, name, host, since));
    let wait = Wait {
        step: step.into(),
        host: host.into(),
    };
    if !req.dry_run && away.waiting(name) != Some(&wait) {
        unsent.queue.push(Deferred::Wait {
            herd: req.herd.clone(),
            name: name.into(),
            wait: Some(wait),
        });
    }
    true
}

/// Frees the LFS locks of `member`, leaving as `outcome`: all of them once
/// it merged, else those its unmerged commits don't touch.
fn free_locks(
    lfs: &dyn LockServers,
    paths: &Paths,
    mailboxes: &dyn Mailboxes,
    member: &AgentRecord,
    outcome: &Outcome,
) -> Vec<String> {
    let unmerged = || crate::lfs_lock::unmerged_of(member);
    let leaving = match outcome {
        Outcome::Merged => crate::lfs_lock::Leaving::Merged,
        _ => crate::lfs_lock::Leaving::Unmerged(&unmerged),
    };
    crate::lfs_lock::free_leaving(lfs, &paths.state, mailboxes, member, leaving)
}

/// What a finished member is retired with: feed's own, or a `reap` request's on the member's host.
pub(crate) struct Reaping<'a> {
    pub herdr: &'a dyn Herdr,
    pub procs: &'a dyn Procs,
    pub shepherd: &'a dyn ShepherdRecord,
    pub mailboxes: &'a dyn Mailboxes,
    pub claude_dir: Option<&'a Path>,
    pub lfs: &'a dyn LockServers,
    /// Whose state dir records the LFS locks taken.
    pub paths: &'a Paths,
    pub guard: &'a Guard,
    /// The pane running loopherd, whose tab is never closed.
    pub own_pane: Option<Pane<'a>>,
}

/// Retires and closes `member`, finished as `outcome`, pushing a line per
/// action to `out`, then, once it is retired, frees its LFS locks as it
/// leaves so. Returns the retire's result and the lines of the locks freed.
pub(crate) fn retire_finished(
    with: &Reaping,
    ledger: &mut dyn Ledger,
    member: &AgentRecord,
    outcome: Outcome,
    out: &mut Vec<String>,
) -> (Result<()>, Vec<String>) {
    let retired = retire_and_close(
        with.herdr,
        with.procs,
        ledger,
        with.shepherd,
        with.guard,
        &member.name,
        SystemTime::now(),
        outcome.clone(),
        with.mailboxes,
        with.claude_dir,
        with.own_pane.as_ref(),
        None,
        out,
    );
    let freed = match is_retired(ledger, &member.name) {
        true => free_locks(with.lfs, with.paths, with.mailboxes, member, &outcome),
        false => vec![],
    };
    (retired, freed)
}

/// How long after `done` retired a member unmerged feed still checks
/// whether it merged after all (D202).
const LATE_MERGE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// The herd's workers that `done` retired unmerged within
/// [`LATE_MERGE_WINDOW`], unreleased, whose after_merge was never taken on or
/// whose LFS locks were kept over unmerged work.
fn late_merge_candidates(
    ledger: &dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    req: &FeedRequest,
) -> Result<Vec<AgentRecord>> {
    let since = SystemTime::now() - LATE_MERGE_WINDOW;
    let recent = |at: &Option<String>| {
        at.as_deref()
            .and_then(|at| humantime::parse_rfc3339(at).ok())
            .is_some_and(|at| at >= since)
    };
    let members = ledger.entries().context("ledger")?.into_values();
    let candidates = members.filter(|e| {
        e.retired
            && !e.is_lead()
            && e.herd.as_deref() == Some(&req.herd)
            && e.outcome == Some(Outcome::Closed)
            && e.released_at.is_none()
            && recent(&e.retired_at)
            && e.hosted_elsewhere(ledger.host()).is_none()
            && (misses_after_merge(queue, e)
                || crate::lfs_lock::holds_kept(req.lfs, &paths.state, e))
    });
    Ok(candidates.collect())
}

/// Whether the retired `member`'s herd has an after_merge no feed took on for it.
fn misses_after_merge(queue: &Queue, member: &AgentRecord) -> bool {
    !queue.after_merge.is_empty() && member.after_merge.is_none()
}

/// For each of `candidates` whose `merged` check passes now, frees the LFS
/// locks kept over its unmerged work, and warns and notes once that its
/// after_merge, if the herd has one, never ran.
fn late_merges(
    ledger: &mut dyn Ledger,
    paths: &Paths,
    queue: &Queue,
    req: &FeedRequest,
    candidates: Vec<AgentRecord>,
    lines: &mut Vec<String>,
    unsent: &mut Unsent,
) {
    for member in &candidates {
        let name = &member.name;
        let check = member.template.as_deref().and_then(|t| queue.merged.get(t));
        let (Some(check), Some(params)) = (check, &member.params) else {
            continue;
        };
        let passed = match check.render(member, params) {
            Ok(command) => run_check(&command, &queue.repo, req.command_timeout),
            Err(e) => Err(format!("{e:#}")),
        };
        match passed {
            Ok(false) => {}
            Err(why) => lines.push(format!(
                "warning: late merged check failed {name} (retired): {why}"
            )),
            Ok(true) => {
                if !req.dry_run {
                    let merged = &Outcome::Merged;
                    lines.extend(free_locks(req.lfs, paths, req.mailboxes, member, merged));
                }
                if !misses_after_merge(queue, member) {
                    continue;
                }
                let never = "it merged after its done check retired it, so after_merge never ran for it; run its commands by hand";
                lines.push(format!("warning: {name}: {never}"));
                if req.dry_run {
                    continue;
                }
                match set_after_merge(ledger, member, AfterMerge::Noted) {
                    Ok(()) => {
                        let text = format!("after_merge never ran: {never}");
                        note(ledger, req, member, &text, lines, unsent)
                    }
                    Err(e) => lines.push(format!("warning: ledger: {name}: {e:#}; not noted")),
                }
            }
        }
    }
}

/// A command of after_merge that the lead running feed may not run.
struct HeldBack {
    command: String,
    switch: Switch,
    herd: String,
    /// Why the lead's switches couldn't be read, counting every switch off.
    unread: Option<String>,
}

impl HeldBack {
    fn note(&self) -> String {
        let command = &self.command;
        let mut why = match self.switch {
            Switch::Pause | Switch::ForceRestart | Switch::ForceRetire => format!(
                "`{command}` is `loopherd {}`, which a lead can never run",
                self.switch.name()
            ),
            switch => format!(
                "`{command}` needs the {} switch, off in {}'s [lead]",
                switch.name(),
                self.herd
            ),
        };
        if let Some(unread) = &self.unread {
            why.push_str(&format!(
                " (its switches couldn't be read, so every switch counts as off: {unread})"
            ));
        }
        why
    }

    fn hint(&self) -> String {
        match self.switch {
            Switch::Pause | Switch::ForceRestart | Switch::ForceRetire => {
                "run its commands by hand".into()
            }
            switch => format!("run its commands by hand, or turn {} on", switch.name()),
        }
    }
}

/// The first of `commands` the lead running feed may not run, as the tool
/// hook would deny that command in the lead's pane.
fn gate(
    ledger: &dyn Ledger,
    paths: &Paths,
    req: &FeedRequest,
    commands: &[String],
) -> Result<Option<HeldBack>> {
    let herd = match &req.lead {
        Some(lead) => lead.herd.clone(),
        None => {
            let pane = req.own_pane.as_deref().map(|id| Pane {
                id,
                socket: req.own_socket.as_deref(),
                lineage: &req.own_lineage,
            });
            let Some(lead) = pane.map(|p| lead_in(ledger, &p)).transpose()?.flatten() else {
                return Ok(None);
            };
            lead.herd.unwrap_or_default()
        }
    };
    let (switches, unread) = match lead_switches(paths, &herd) {
        Ok(switches) => (switches, None),
        Err(e) => (Default::default(), Some(format!("{e:#}"))),
    };
    Ok(commands.iter().find_map(|command| {
        let switch = needs(command).into_iter().find(|s| !s.on(&switches))?;
        Some(HeldBack {
            command: command.clone(),
            switch,
            herd: herd.clone(),
            unread: unread.clone(),
        })
    }))
}

/// What a member's `merged` check says of its `after_merge`.
pub(crate) enum MergeState {
    /// It is to run, for these PRs where the check names any.
    Due(BTreeSet<u64>),
    /// It has run, unnamed until now; these PRs count as those it ran for.
    FirstNamed(BTreeSet<u64>),
    /// Nothing is to run.
    Settled,
    /// The check can't tell, for this reason, so the member is kept.
    Unread(String),
}

impl MergeState {
    /// Judges what `member`'s merged check `found`.
    pub(crate) fn of(
        member: &AgentRecord,
        found: Result<Option<BTreeSet<u64>>, String>,
    ) -> MergeState {
        let ran = member.after_merge.is_some();
        let known = &member.merged_prs;
        match found {
            Err(_) if ran && known.is_empty() => MergeState::Settled,
            Err(why) => MergeState::Unread(why),
            Ok(None) if ran && !known.is_empty() => MergeState::Unread(format!(
                "it finds no merge, though it named these merged PRs before: {}",
                listed_prs(known)
            )),
            Ok(None) => MergeState::Settled,
            Ok(Some(prs)) if !ran => MergeState::Due(prs),
            Ok(Some(prs)) if prs.is_subset(known) => MergeState::Settled,
            Ok(Some(prs)) if known.is_empty() => MergeState::FirstNamed(prs),
            Ok(Some(prs)) => MergeState::Due(prs),
        }
    }
}

pub(crate) fn listed_prs(prs: &BTreeSet<u64>) -> String {
    let prs: Vec<String> = prs.iter().map(u64::to_string).collect();
    prs.join(", ")
}

fn unread_merges(member: &AgentRecord, why: &str) -> String {
    let until = match member.after_merge {
        None => "after_merge runs",
        Some(_) => "its merges can be read",
    };
    format!(
        "warning: merged check failed {}: {why}; keeping it until {until}",
        member.name
    )
}

fn kept_for_after_merge(name: &str) -> String {
    format!("kept {name}: it merged after its merged check ran; after_merge runs next feed")
}

/// Handles the after_merge of `member`, whose merged check named `prs`:
/// prints it in a dry run, else records it in the ledger as pending on this
/// feed or, when `held_back`, notes why it won't run. Returns whether its
/// commands are still to run.
#[allow(clippy::too_many_arguments)]
fn after_merge(
    ledger: &mut dyn Ledger,
    queue: &Queue,
    req: &FeedRequest,
    member: &AgentRecord,
    prs: &BTreeSet<u64>,
    held_back: &Option<HeldBack>,
    lines: &mut Vec<String>,
    unsent: &mut Unsent,
) -> Result<bool> {
    let name = &member.name;
    if req.dry_run {
        lines.push(match held_back {
            Some(held) => format!("would not run after_merge for {name}: {}", held.note()),
            None => format!(
                "would run after_merge for {name}: {}",
                queue.after_merge.join("; ")
            ),
        });
        return Ok(false);
    }
    let state = match held_back {
        None => AfterMerge::Pending { owner: req.owner },
        Some(_) => AfterMerge::Noted,
    };
    update_run(ledger, member, &mut |r| {
        r.after_merge = Some(state.clone());
        r.merged_prs.extend(prs);
    })
    .context("ledger")?;
    let Some(held) = held_back else {
        return Ok(true);
    };
    lines.push(format!("after_merge {name}: not run: {}", held.note()));
    let text = format!("after_merge not run: {}; {}", held.note(), held.hint());
    note(ledger, req, member, &text, lines, unsent);
    Ok(false)
}

/// Marks `member`'s after_merge noted and notes it interrupted, when it is
/// still pending on the exited feed `owner`. A dry run only says so.
fn interrupted(
    ledger: &mut dyn Ledger,
    req: &FeedRequest,
    member: &AgentRecord,
    owner: Process,
    why: &str,
    lines: &mut Vec<String>,
    unsent: &mut Unsent,
) -> Result<()> {
    let name = &member.name;
    let shown = private_names::member(name);
    if req.dry_run {
        lines.push(format!("would note after_merge {shown}: interrupted"));
        return Ok(());
    }
    let pending = Some(AfterMerge::Pending { owner });
    let mut claimed = false;
    ledger
        .update(name, &mut |r| {
            // `owner` may have noted it and exited since this feed read the ledger.
            claimed = r.after_merge == pending;
            if claimed {
                r.after_merge = Some(AfterMerge::Noted);
            }
            Ok(())
        })
        .context("ledger")?;
    if claimed {
        lines.push(format!("after_merge {shown}: interrupted"));
        let text = format!(
            "after_merge interrupted: {why}; check what ran and finish its commands by hand"
        );
        note(ledger, req, member, &text, lines, unsent);
    }
    Ok(())
}

/// Notes interrupted every after_merge still pending on this feed's
/// `req.owner`, for a feed that failed and whose process lives on, as a
/// broker's does, saying `why` in each member's note. Then sends the notes
/// that feed left in `unsent`, which no later feed would; its reaps are
/// dropped, as the next feed finds those members again. Returns a line per
/// member, and a warning per step that failed.
pub fn abandon(
    ledger: &mut dyn Ledger,
    req: &FeedRequest,
    why: &str,
    unsent: &mut Unsent,
) -> Vec<String> {
    let mut lines = vec![];
    let pending = Some(AfterMerge::Pending { owner: req.owner });
    let members: Vec<AgentRecord> = match ledger.entries() {
        Ok(entries) => entries
            .into_values()
            .filter(|r| r.after_merge == pending)
            .collect(),
        Err(e) => {
            lines.push(format!("warning: ledger: {e:#}; after_merge left pending"));
            vec![]
        }
    };
    for member in &members {
        if let Err(e) = interrupted(ledger, req, member, req.owner, why, &mut lines, unsent) {
            let (name, why) = failed_for(&member.name, &e);
            lines.push(format!("warning: {name}: {why}; after_merge left pending"));
        }
    }
    unsent
        .queue
        .retain(|deferred| !matches!(deferred, Deferred::Reap { .. }));
    unsent.send_all(req, &mut lines);
    lines
}

fn set_after_merge(ledger: &mut dyn Ledger, member: &AgentRecord, state: AfterMerge) -> Result<()> {
    update_run(ledger, member, &mut |r| r.after_merge = Some(state.clone()))
}

/// Applies `change` to the record of `member`'s run. One of a newer run that
/// took its name since `member` was read is left unchanged.
fn update_run(
    ledger: &mut dyn Ledger,
    member: &AgentRecord,
    change: &mut dyn FnMut(&mut AgentRecord),
) -> Result<()> {
    ledger.update(&member.name, &mut |r| {
        if r.created == member.created {
            change(r);
        }
        Ok(())
    })?;
    Ok(())
}

/// Appends `text` to `member`'s mailbox as a note, warning in `lines` if it
/// can't. A member on another host has its host append it, which alone
/// writes its mailbox, left in `unsent` to send.
fn note(
    ledger: &dyn Ledger,
    req: &FeedRequest,
    member: &AgentRecord,
    text: &str,
    lines: &mut Vec<String>,
    unsent: &mut Unsent,
) {
    let name = &member.name;
    if let Some(host) = member.hosted_elsewhere(ledger.host()) {
        unsent.queue.push(Deferred::Note {
            herd: member.herd.clone().unwrap_or_else(|| req.herd.clone()),
            host: host.into(),
            name: name.clone(),
            created: member.created.clone(),
            text: text.into(),
        });
        return;
    }
    let entry = Entry::new(SystemTime::now(), Body::Note { text: text.into() });
    if let Err(e) = req.mailboxes.append(name, &entry) {
        let (name, why) = failed_for(name, &e);
        lines.push(format!("warning: note to {name}'s mailbox: {why}"));
    }
}

/// `name` and `e`, a failure to write what is kept of that member, as a line
/// shows them. An answer leaves `e` out for a private one, whose name it may hold.
fn failed_for<'a>(name: &'a str, e: &anyhow::Error) -> (Cow<'a, str>, String) {
    let shown = private_names::member(name);
    let why = match shown == name {
        true => format!("{e:#}"),
        false => "it failed".into(),
    };
    (shown, why)
}

/// after_merge work `feed` recorded under its lock, for [`run_after_merge`].
#[derive(Debug)]
pub struct Pending {
    repo: PathBuf,
    commands: Vec<String>,
    members: Vec<AgentRecord>,
}

/// Runs the after_merge `fed` left pending, once per member, appending a
/// line each to `fed.lines` and a note to the member's mailbox, then
/// marking it noted. Call it after releasing feed's lock: it waits for,
/// then holds, its own lock beside it, so two live feeds never run
/// after_merge at once.
pub fn run_after_merge(
    ledger: &mut dyn Ledger,
    req: &FeedRequest,
    fed: &mut Fed,
    unsent: &mut Unsent,
) -> Result<()> {
    let Some(pending) = fed.pending.take() else {
        return Ok(());
    };
    let lock = req.locks.after_merge(req.after_merge_wait)?;
    for member in &pending.members {
        let name = &member.name;
        let (line, text) = match run_commands(
            &pending.commands,
            &pending.repo,
            &std::env::temp_dir(),
            &[],
            req.after_merge_timeout,
        ) {
            None => ("ok".to_string(), "after_merge ok".to_string()),
            Some(Failure { why, tail, .. }) => {
                if fed.code == 0 {
                    fed.code = 1;
                }
                (
                    format!("failed: {why}"),
                    format!("after_merge failed: {why}{tail}"),
                )
            }
        };
        fed.lines.push(format!("after_merge {name}: {line}"));
        // Marked first, so a failed write leaves only the next feed's interrupted note.
        match set_after_merge(ledger, member, AfterMerge::Noted) {
            Ok(()) => note(ledger, req, member, &text, &mut fed.lines, unsent),
            Err(e) => fed
                .lines
                .push(format!("warning: ledger: {name}: {e:#}; not noted")),
        }
    }
    drop(lock);
    unsent.send_all(req, &mut fed.lines);
    Ok(())
}

/// Lines of a failed command's output a note keeps, and at most how many bytes.
const TAIL_LINES: usize = 20;
const TAIL_BYTES: usize = 4000;

/// How the first of [`run_commands`]'s commands to fail failed.
#[derive(Debug, PartialEq)]
pub(crate) struct Failure {
    /// The command and its exit.
    pub why: String,
    /// The last lines of its output, as [`tail`] gives them.
    pub tail: String,
    /// Whether its output, all of it, says it ran out of disk space.
    pub out_of_space: bool,
}

/// Runs `commands` in order in `repo`, without the environment variables
/// `unset`, stopping at the first failure. Their output goes to a log in
/// `logs`, deleted at the end.
pub(crate) fn run_commands(
    commands: &[String],
    repo: &Path,
    logs: &Path,
    unset: &[&str],
    timeout: Duration,
) -> Option<Failure> {
    // A file rather than a pipe, so a command killed at the timeout still leaves its output.
    let log = match tempfile::Builder::new()
        .prefix("loopherd-after-merge-")
        .suffix(".log")
        .tempfile_in(logs)
    {
        Ok(log) => log,
        Err(e) => {
            let why = format!("could not create its log: {e}");
            return Some(Failure {
                out_of_space: says_out_of_space(why.as_bytes()),
                why,
                tail: String::new(),
            });
        }
    };
    for command in commands {
        let script = format!("exec >\"$LOOPHERD_AFTER_MERGE_LOG\" 2>&1\n{command}");
        let ran = posix(&script).and_then(|mut sh| {
            sh.env("LOOPHERD_AFTER_MERGE_LOG", posix_path(log.path()))
                .current_dir(repo);
            for name in unset {
                sh.env_remove(name);
            }
            run_tree_within(&mut sh, timeout)
        });
        let why = match ran {
            Ok(Some(output)) if output.status.success() => continue,
            Ok(Some(output)) => match output.status.code() {
                Some(code) => format!("exit {code}"),
                None => output.status.to_string(),
            },
            Ok(None) => format!("timed out after {}", humantime::format_duration(timeout)),
            Err(e) => format!("could not run in {}: {e:#}", repo.display()),
        };
        let end = read_end(log.path()).unwrap_or_default();
        return Some(Failure {
            why: format!("`{command}` {why}"),
            tail: tail(&String::from_utf8_lossy(&end)),
            out_of_space: std::fs::File::open(log.path())
                .is_ok_and(|log| says_out_of_space(std::io::BufReader::new(log))),
        });
    }
    None
}

/// Whether a line of `output` holds the system's message for a full disk or
/// a used-up disk quota.
fn says_out_of_space(mut output: impl std::io::BufRead) -> bool {
    const MESSAGES: [&str; 2] = ["No space left on device", "Disk quota exceeded"];
    let mut line = vec![];
    while output.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text = String::from_utf8_lossy(&line);
        if MESSAGES.iter().any(|message| text.contains(message)) {
            return true;
        }
        line.clear();
    }
    false
}

/// The file's last `2 * TAIL_BYTES` bytes: enough for [`tail`], whose cut
/// drops any line this one splits.
fn read_end(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(2 * TAIL_BYTES as u64)))?;
    let mut end = vec![];
    file.read_to_end(&mut end)?;
    Ok(end)
}

/// `output`'s last [`TAIL_LINES`] lines, cut to their last [`TAIL_BYTES`],
/// on a line of its own; empty for no output.
fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    if tail.is_empty() {
        return tail;
    }
    if tail.len() <= TAIL_BYTES {
        return format!("\n{tail}");
    }
    let mut start = tail.len() - TAIL_BYTES;
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    format!("\n…{}", &tail[start..])
}

/// Whether the ledger marks `name` retired; false if it can't be read.
fn is_retired(ledger: &dyn Ledger, name: &str) -> bool {
    ledger
        .entries()
        .is_ok_and(|e| e.get(name).is_some_and(|r| r.retired))
}

/// Whether `command` reports its member finished: exit 0 yes, exit 1 no,
/// anything else an error describing what happened.
pub(crate) fn run_check(command: &str, repo: &Path, timeout: Duration) -> Result<bool, String> {
    Ok(passing_output(command, repo, timeout)?.is_some())
}

/// Like [`run_check`] for a `merged` check: `None` when nothing merged, else
/// the merged PRs it names, each a line of its output holding only a number.
pub(crate) fn run_merged_check(
    command: &str,
    repo: &Path,
    timeout: Duration,
) -> Result<Option<BTreeSet<u64>>, String> {
    let output = passing_output(command, repo, timeout)?;
    Ok(output.map(|output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }))
}

/// The output of a check that exits 0, `None` for one that exits 1.
fn passing_output(command: &str, repo: &Path, timeout: Duration) -> Result<Option<Output>, String> {
    let ran = snippet(command).and_then(|mut sh| run_tree_within(sh.current_dir(repo), timeout));
    let output = match ran {
        Ok(Some(output)) => output,
        Ok(None) => {
            return Err(format!(
                "timed out after {}",
                humantime::format_duration(timeout)
            ));
        }
        Err(e) => return Err(format!("run in {}: {e:#}", repo.display())),
    };
    match output.status.code() {
        Some(0) => Ok(Some(output)),
        Some(1) => Ok(None),
        _ => Err(failure(&output)),
    }
}

/// `output`'s exit status, with its stderr if it wrote any.
fn failure(output: &Output) -> String {
    let status = match output.status.code() {
        Some(code) => format!("exit {code}"),
        None => output.status.to_string(),
    };
    match String::from_utf8_lossy(&output.stderr).trim() {
        "" => status,
        stderr => format!("{status}: {}", private_names::quoted(stderr)),
    }
}

/// The task's template and params. A template word naming none of the
/// queue's templates, an attended one, or a wrong param count, is a bad
/// line; nothing else is.
fn task_params<'q>(queue: &'q Queue, task: &str) -> Result<(&'q str, Vec<String>)> {
    let mut words = task.split_whitespace();
    let (template, names) = if queue.routed {
        let word = words.next().unwrap_or_default();
        queue.templates.get_key_value(word).with_context(|| {
            let known: Vec<&str> = queue.templates.keys().map(String::as_str).collect();
            format!(
                "the queue has no template {} (it has: {})",
                private_names::quoted(word),
                known.join(", ")
            )
        })?
    } else {
        queue
            .templates
            .first_key_value()
            .context("the queue has no template")?
    };
    if queue.attended.contains(template) {
        bail!("template {template} is attended, so only add starts it");
    }
    if queue.slotless.contains(template) {
        bail!("template {template} has slot = false, so only add starts it");
    }
    let params: Vec<String> = words.map(String::from).collect();
    if params.len() != names.len() {
        bail!(
            "template {template} takes {} param{} ({}), got {}",
            names.len(),
            if names.len() == 1 { "" } else { "s" },
            names.join(", "),
            params.len()
        );
    }
    Ok((template, params))
}

fn task_request(
    paths: &Paths,
    herd: &str,
    ready_timeout: Duration,
    sandbox: crate::sandbox::Probe,
    template: &str,
    params: Vec<String>,
) -> Result<Planned> {
    let request = crate::herd::planned(
        paths,
        &AddRequest {
            herd: herd.into(),
            template: template.into(),
            params,
            claude_args: vec![],
            ready_timeout,
            return_pane: None,
            focus: false,
            sandbox,
            requester: None,
        },
    )
    .map_err(|e| match e.downcast::<BadParam>() {
        // The value is the source's own word, not one a sender typed.
        Ok(mut bad) => {
            bad.value = private_names::quoted(&bad.value).into_owned();
            bad.into()
        }
        Err(e) => e,
    })?;
    // A name with a cut in it is as bad, and what's said of it holds no private one.
    validate_name(&request.name)
        .or_else(|_| validate_name(&private_names::quoted(&request.name)))
        .context(BadName)?;
    Ok(request)
}

/// `why` `request` can't start, with the worktree its task's words name as an answer may show it.
fn shown_why(request: &SpawnRequest, why: &str) -> String {
    let (Some(Checkout::Branch(slug)) | Some(Checkout::Detached(slug))) = &request.worktree else {
        return why.into();
    };
    let worktree = worktree_path(&request.repo, slug);
    // A name ends at the `/` of a branch, but not at the `-` that stands for it in the path.
    let shown = worktree_path(&request.repo, &private_names::quoted(slug));
    why.replace(
        &worktree.display().to_string(),
        &private_names::path(&shown),
    )
}

/// Marks the error for a task whose member name breaks the name rule.
#[derive(Debug)]
struct BadName;

impl std::fmt::Display for BadName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("name")
    }
}

/// The source's stdout and stderr; fails if it exits non-zero or outruns
/// `timeout`.
pub(crate) fn run_source(queue: &Queue, timeout: Duration) -> Result<(String, String)> {
    run_in_repo(&queue.source, &queue.repo, timeout)
}

/// `command`'s stdout and stderr, run by a POSIX shell in `repo`; fails like [`run_source`].
pub(crate) fn run_in_repo(
    command: &str,
    repo: &Path,
    timeout: Duration,
) -> Result<(String, String)> {
    run_shown_as(command, command, repo, timeout)
}

/// [`run_in_repo`], whose failure names `command` as `shown`.
fn run_shown_as(
    shown: &str,
    command: &str,
    repo: &Path,
    timeout: Duration,
) -> Result<(String, String)> {
    let output = snippet(command)
        .and_then(|mut sh| run_tree_within(sh.current_dir(repo), timeout))
        .with_context(|| format!("run in {}", repo.display()))?
        .with_context(|| {
            format!(
                "{shown:?} timed out after {}",
                humantime::format_duration(timeout)
            )
        })?;
    if !output.status.success() {
        let failed = format!("{shown:?} failed ({})", output.status);
        match String::from_utf8_lossy(&output.stderr).trim() {
            "" => bail!(failed),
            stderr => bail!("{failed}: {}", private_names::quoted(stderr)),
        }
    }
    Ok((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[test]
    fn an_after_merge_commands_output_goes_to_its_log_and_a_failure_keeps_its_tail() {
        let repo = tempfile::tempdir().unwrap();
        let commands = ["true".to_string(), "echo out; echo err >&2; exit 4".into()];

        let logs = tempfile::tempdir().unwrap();
        let failed = run_commands(
            &commands,
            repo.path(),
            logs.path(),
            &[],
            Duration::from_secs(20),
        );

        assert_eq!(
            failed,
            Some(Failure {
                why: "`echo out; echo err >&2; exit 4` exit 4".into(),
                tail: "\nout\nerr".into(),
                out_of_space: false,
            })
        );
        assert_eq!(std::fs::read_dir(logs.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_check_runs_in_the_repo_and_its_exit_says_whether_the_member_finished() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("done"), "").unwrap();
        let check = |command: &str| run_check(command, repo.path(), Duration::from_secs(20));

        assert_eq!(check("test -e done"), Ok(true));
        assert_eq!(check("test -e missing"), Ok(false));
        assert_eq!(check("echo broke >&2; exit 2"), Err("exit 2: broke".into()));
    }

    #[test]
    fn a_check_hands_git_an_origin_ref_path_unconverted() {
        let repo = tempfile::tempdir().unwrap();
        crate::worktree::testing::repo_with_origin_main_file(
            repo.path(),
            ".scratch/f/a.md",
            "done\n",
        );

        let check = r#"test "$(git show origin/main:.scratch/f/a.md)" = done"#;

        assert_eq!(
            run_check(check, repo.path(), Duration::from_secs(20)),
            Ok(true)
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    use crate::lock::Lock;

    use super::*;

    /// A feed that has nothing for other hosts.
    fn feed(
        herdr: &dyn Herdr,
        ledger: &mut dyn Ledger,
        paths: &Paths,
        req: &FeedRequest,
        inherited_workspace: Option<&str>,
    ) -> Result<Fed> {
        let unsent = &mut Unsent::default();
        let fed = super::feed(herdr, ledger, paths, req, inherited_workspace, unsent)?;
        assert!(unsent.queue.is_empty(), "{unsent:?}");
        Ok(fed)
    }

    fn run_after_merge(ledger: &mut dyn Ledger, req: &FeedRequest, fed: &mut Fed) -> Result<()> {
        super::run_after_merge(ledger, req, fed, &mut Unsent::default())
    }

    /// Feeds, sends what it left for other hosts and runs its after_merge, as a broker does.
    fn feed_through(
        herdr: &dyn Herdr,
        ledger: &mut dyn Ledger,
        paths: &Paths,
        req: &FeedRequest,
    ) -> Result<Fed> {
        let mut unsent = Unsent::default();
        let mut fed = super::feed(herdr, ledger, paths, req, Some("w1"), &mut unsent)?;
        send_elsewhere(req, &mut fed, &mut unsent);
        super::run_after_merge(ledger, req, &mut fed, &mut unsent)?;
        Ok(fed)
    }
    use crate::herd::Paths;
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::{AgentRecord, MemLedger};
    use crate::lfs_lock::LockServer;
    use crate::lfs_lock::fake::{FakeLfs, FakeUser};
    use crate::process::FakeProcs;

    /// The process each test feed runs as, live in [`LIVE`].
    const OWNER: Process = Process { pid: 7, start: 70 };

    static LIVE: std::sync::LazyLock<FakeProcs> = std::sync::LazyLock::new(|| {
        let mut procs = FakeProcs::default();
        procs.add(OWNER.pid, "/usr/bin/loopherd", 1, OWNER.start);
        procs
    });

    struct Setup {
        config: tempfile::TempDir,
        repo: tempfile::TempDir,
    }

    impl Setup {
        /// A herd `prs` whose queue runs `source` with at most `max` members.
        fn new(source: &str, max: i64) -> Setup {
            Setup::with_template(source, max, "")
        }

        /// Like `new`, with `done` as template `pr`'s done check.
        fn with_done(source: &str, max: i64, done: &str) -> Setup {
            Setup::with_template(source, max, &format!("done = {done:?}\n"))
        }

        fn with_template(source: &str, max: i64, extra: &str) -> Setup {
            let config = tempfile::tempdir().unwrap();
            let repo = tempfile::tempdir().unwrap();
            fs::create_dir(config.path().join("herds")).unwrap();
            let herd = format!(
                "repo = {:?}\n[template.pr]\nparams = [\"number\"]\nname = \"zpr-{{number}}\"\n\
                 prompt = \"review {{number}}\"\n{extra}[queue]\ntemplate = \"pr\"\nsource = {:?}\nmax = {max}\n",
                repo.path().display().to_string(),
                source
            );
            fs::write(config.path().join("herds/prs.toml"), herd).unwrap();
            Setup { config, repo }
        }

        /// A herd `prs` whose queue routes each task to template `card` or
        /// `research`, by its first word.
        fn routed(source: &str, max: i64) -> Setup {
            let setup = Setup::new(source, max);
            let herd = format!(
                "repo = {:?}\n\
                 [template.card]\nparams = [\"card\"]\nname = \"lh-{{card}}\"\n\
                 prompt = \"build {{card}}\"\ndone = \"test -f done-{{card}}\"\n\
                 [template.research]\nparams = [\"card\"]\nname = \"research-{{card}}\"\n\
                 prompt = \"research {{card}}\"\ndone = \"test -f researched-{{card}}\"\n\
                 [queue]\ntemplates = [\"card\", \"research\"]\nsource = {:?}\nmax = {max}\n",
                setup.repo.path().display().to_string(),
                source
            );
            fs::write(setup.config.path().join("herds/prs.toml"), herd).unwrap();
            setup
        }

        /// A herd `prs` running the documented routed queue against a fake
        /// `scripts/trello` whose `cards` prints `cards` (tab-separated,
        /// `\\n`-escaped) and whose `show LH-<n>` prints the repo's `show-LH-<n>`.
        fn documented_routed(cards: &str) -> Setup {
            let setup = Setup::new("true", 1);
            let prompts = setup.config.path().join("herds/docs/agents");
            fs::create_dir_all(&prompts).unwrap();
            fs::write(
                prompts.join("grill-batch-prompt.md"),
                include_str!("../docs/agents/grill-batch-prompt.md"),
            )
            .unwrap();
            let scripts = setup.repo.path().join("scripts");
            fs::create_dir(&scripts).unwrap();
            crate::test_fakes::executable(
                &scripts.join("trello"),
                format!(
                    "#!/bin/sh\ncase $1 in show) cat \"show-$2\" ;; *) printf '{cards}' ;; esac\n"
                ),
            );
            fs::write(
                setup.config.path().join("herds/prs.toml"),
                format!(
                    "repo = {:?}\n[template.card]\nparams = [\"card\", \"type\", \"slug\"]\n\
                     name = \"lh-{{card}}\"\nbranch = \"{{type}}/LH-{{card}}-{{slug}}\"\n\
                     prompt = \"build {{card}}\"\n{}",
                    setup.repo.path().display().to_string(),
                    include_str!("../docs/examples/loopherd-cards-routed.toml")
                        .replace("<gh-user>", "snuedev")
                ),
            )
            .unwrap();
            setup
        }

        /// The worktree each task the queue's `source` prints would check out.
        fn documented_checkouts(&self) -> Vec<Option<Checkout>> {
            let queue = crate::herd::queue(&self.paths(), "prs").unwrap();
            let (output, _) = run_source(&queue, Duration::from_secs(1)).unwrap();
            output
                .lines()
                .map(|task| {
                    let (template, params) = task_params(&queue, task).unwrap();
                    let req = FeedRequest {
                        shepherd: &crate::authority::MemShepherd::default(),
                        herd: "prs".into(),
                        dry_run: true,
                        ready_timeout: Duration::ZERO,
                        command_timeout: Duration::from_secs(1),
                        own_pane: None,
                        own_lineage: vec![],
                        own_socket: None,
                        mailboxes: &FileMailboxes::at(&PathBuf::from("/nonexistent/reports")),
                        claude_dir: None,
                        after_merge_timeout: Duration::from_secs(5),
                        after_merge_wait: Duration::from_secs(5),
                        owner: OWNER,
                        procs: &*LIVE,
                        paused: Box::leak(Box::new(crate::authority::MemPaused::default())),
                        locks: &crate::authority::MemLocks::default(),
                        lead: None,
                        sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
                        lfs: &crate::lfs_lock::GitLfs,
                        requester: None,
                        elsewhere: None,
                        reserve: None,
                    };
                    task_request(
                        &self.paths(),
                        &req.herd,
                        req.ready_timeout,
                        req.sandbox,
                        template,
                        params,
                    )
                    .unwrap()
                    .worktree
                    .clone()
                })
                .collect()
        }

        fn tasks(&self, tasks: &str) {
            fs::write(self.repo.path().join("tasks"), tasks).unwrap();
        }

        fn touch(&self, file: &str) {
            fs::write(self.repo.path().join(file), "").unwrap();
        }

        fn paths(&self) -> Paths {
            Paths::under(self.config.path())
        }

        fn feed(&self, herdr: &FakeHerdr, ledger: &mut MemLedger, dry_run: bool) -> Result<Fed> {
            self.feed_from(herdr, ledger, dry_run, None)
        }

        /// Like `feed`, run in `pane` of the herdr at socket `/s`.
        fn feed_from(
            &self,
            herdr: &FakeHerdr,
            ledger: &mut MemLedger,
            dry_run: bool,
            pane: Option<&str>,
        ) -> Result<Fed> {
            let req = self.request(dry_run, pane);
            feed_through(herdr, ledger, &self.paths(), &req)
        }

        fn request(&self, dry_run: bool, pane: Option<&str>) -> FeedRequest<'static> {
            FeedRequest {
                paused: Box::leak(Box::new(crate::pause::FilePaused::new(
                    &self.paths().paused,
                ))),
                ..request_to(self.config.path().join("reports"), dry_run, pane)
            }
        }

        /// A herd `prs` whose template `pr` has done and merged checks
        /// testing for `done-<n>` and `merged-<n>`, with `after_merge` set
        /// to the TOML array `commands`, and `lead` appended.
        fn after_merge(commands: &str, lead: &str) -> Setup {
            let checks = "done = \"test -f done-{number}\"\nmerged = \"test -f merged-{number}\"\n";
            Setup::after_merge_checks(commands, checks, lead)
        }

        /// Like `after_merge`, with `checks` as template `pr`'s check lines.
        fn after_merge_checks(commands: &str, checks: &str, lead: &str) -> Setup {
            let setup = Setup::new("cat tasks", 5);
            let herd = format!(
                "repo = {:?}\nafter_merge = {commands}\n\
                 [template.pr]\nparams = [\"number\"]\nname = \"zpr-{{number}}\"\n\
                 prompt = \"review {{number}}\"\n{checks}\
                 [queue]\ntemplate = \"pr\"\nsource = \"cat tasks\"\nmax = 5\n{lead}",
                setup.repo.path().display().to_string(),
            );
            fs::write(setup.config.path().join("herds/prs.toml"), herd).unwrap();
            setup
        }

        fn read(&self, file: &str) -> Option<String> {
            fs::read_to_string(self.repo.path().join(file)).ok()
        }

        /// The text of each note in `name`'s mailbox.
        fn notes(&self, name: &str) -> Vec<String> {
            let mailbox = self
                .config
                .path()
                .join(format!("reports/{name}/mailbox.jsonl"));
            let Ok(text) = fs::read_to_string(mailbox) else {
                return vec![];
            };
            text.lines()
                .filter_map(|line| match serde_json::from_str(line).unwrap() {
                    Entry {
                        body: Body::Note { text },
                        ..
                    } => Some(text),
                    _ => None,
                })
                .collect()
        }
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "loopherd")])
    }

    fn member(name: &str, herd: Option<&str>, retired: bool) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w1:p9".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: None,
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: None,
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-11-01T00:00:00Z".into(),
            retired,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: herd.map(str::to_string),
            shepherd: None,
            template: herd.map(|_| "pr".to_string()),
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

    fn ledger(members: &[AgentRecord]) -> MemLedger {
        MemLedger(
            members
                .iter()
                .map(|m| (m.name.clone(), m.clone()))
                .collect(),
            vec![],
        )
    }

    #[test]
    fn fills_free_slots_in_source_order_counting_every_unretired_member() {
        let setup = Setup::new("printf '1\\n2\\n3\\n'", 2);
        let herdr = herdr();
        let mut ledger = ledger(&[
            member("zpr-9", Some("prs"), false),
            member("zpr-8", Some("prs"), true),
            member("other", Some("issues"), false),
            member("loner", None, false),
        ]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "skipped: no slot zpr-2",
                "skipped: no slot zpr-3",
                "prs: 0 retired, 1 added, 2 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
        assert_eq!(herdr.prompts(), [("zpr-1".into(), "review 1".into())]);
        assert_eq!(
            ledger.0["zpr-1"].params,
            Some([("number".to_string(), "1".to_string())].into())
        );
    }

    #[test]
    fn a_hosts_max_in_config_toml_overrides_the_herds() {
        let setup = Setup::new("printf '1\\n2\\n3\\n'", 1);
        let config = setup.config.path().join("config.toml");
        fs::write(config, "[max]\nprs = 2\nother = 9\n").unwrap();
        let herdr = herdr();
        let mut ledger = ledger(&[]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "added zpr-2",
                "skipped: no slot zpr-3",
                "prs: 0 retired, 2 added, 1 skipped, 0 errors",
            ]
        );
    }

    #[test]
    fn the_source_runs_in_the_hosts_own_repo_for_the_herd() {
        let setup = Setup::new("cat tasks", 1);
        let here = tempfile::tempdir().unwrap();
        fs::write(here.path().join("tasks"), "5\n").unwrap();
        let repos = format!("[repos]\nprs = {:?}\n", here.path().display().to_string());
        fs::write(setup.config.path().join("config.toml"), repos).unwrap();
        let herdr = herdr();
        let mut ledger = ledger(&[]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "added zpr-5", "{:?}", fed.lines);
    }

    #[test]
    fn skips_names_already_in_the_ledger_retired_or_not_and_repeats_in_the_source() {
        let setup = Setup::new("printf '# open PRs\\n\\n7\\n  8  \\n1\\n7\\n'", 5);
        let herdr = herdr();
        let mut ledger = ledger(&[member("zpr-1", Some("prs"), true)]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-7",
                "added zpr-8",
                "skipped: exists zpr-1",
                "skipped: exists zpr-7",
                "prs: 0 retired, 2 added, 2 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
    }

    #[test]
    fn a_released_name_is_fed_again_as_a_fresh_member() {
        let setup = Setup::new("printf '1\\n2\\n'", 5);
        let herdr = herdr();
        let mut released = member("zpr-1", Some("prs"), true);
        released.released_at = Some("2026-11-16T12:00:00Z".into());
        let mut ledger = ledger(&[released, member("zpr-2", Some("prs"), true)]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "skipped: exists zpr-2",
                "prs: 0 retired, 1 added, 1 skipped, 0 errors",
            ]
        );
        let fresh = &ledger.0["zpr-1"];
        assert!(!fresh.retired);
        assert_eq!(fresh.released_at, None);
    }

    #[test]
    fn stats_keeps_a_released_members_earlier_run_beside_its_new_one() {
        let setup = Setup::new("printf '1\\n'", 5);
        let herdr = herdr();
        let mut released = member("zpr-1", Some("prs"), true);
        released.retired_at = Some("2026-11-02T00:00:00Z".into());
        released.released_at = Some("2026-11-16T12:00:00Z".into());
        let mut ledger = ledger(&[released]);

        setup.feed(&herdr, &mut ledger, false).unwrap();

        let reports = tempfile::tempdir().unwrap();
        let query = crate::stats::Query {
            herd: None,
            gates: None,
            window: crate::usage::Window::default(),
            now: SystemTime::now(),
            claude_dir: None,
        };
        let (herds, _) =
            crate::stats::stats(&ledger, &FileMailboxes::at(reports.path()), &query).unwrap();
        let earlier: Vec<_> = herds[0]
            .retired
            .iter()
            .map(|r| (r.name.as_str(), r.started.as_str(), r.total_secs))
            .collect();
        assert_eq!(earlier, [("zpr-1", "2026-11-01T00:00:00Z", Some(86_400))]);
        let open: Vec<_> = herds[0].open.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(open, ["zpr-1"]);
        assert_ne!(herds[0].open[0].started, "2026-11-01T00:00:00Z");
    }

    #[test]
    fn a_feed_reads_a_remote_authoritys_people_once_for_all_it_starts_and_planning_never() {
        let setup = Setup::new("seq 1 5", 2);
        let paths = setup.paths();
        let remote = crate::test_fakes::HangsUp::hosting(paths.config_dir());
        let queue = crate::herd::queue(&paths, "prs").unwrap();
        let tasks = "1\n2\n3\n4\n5\n";
        let mut ledger = MemLedger::default();

        assert_eq!(listed(&paths, &queue, "prs", tasks).names.len(), 5);
        let found = claimable(&ledger, &paths, &queue, "prs", &[], tasks).unwrap();
        assert_eq!(found.count, 5);
        let blocked: sandbox::Probe = |_| Ok(crate::sandbox::Sockets::Blocked);
        let ready = startable(&ledger, &paths, &queue, "prs", tasks, blocked).unwrap();
        assert_eq!(ready.names.len(), 2);
        setup.feed(&herdr(), &mut ledger, true).unwrap();
        assert_eq!(remote.reads(), 0);

        let fed = setup.feed(&herdr(), &mut ledger, false).unwrap();
        assert_eq!(
            fed.lines.last().unwrap(),
            "prs: 0 retired, 2 added, 3 skipped, 0 errors"
        );
        assert_eq!(remote.reads(), 1);

        setup.feed(&herdr(), &mut ledger, false).unwrap();
        assert_eq!(remote.reads(), 1, "a feed with no free slot starts nothing");
    }

    #[test]
    fn claimable_counts_a_released_name_as_free() {
        let setup = Setup::new("true", 5);
        let mut released = member("zpr-1", Some("prs"), true);
        released.released_at = Some("2026-11-16T12:00:00Z".into());
        let ledger = ledger(&[released, member("zpr-2", Some("prs"), true)]);
        let paths = setup.paths();
        let queue = crate::herd::queue(&paths, "prs").unwrap();

        let names = claimable(&ledger, &paths, &queue, "prs", &[], "1\n2\n")
            .unwrap()
            .names;

        assert_eq!(names, ["zpr-1"]);
    }

    #[test]
    fn a_line_with_the_wrong_param_count_is_an_error_and_the_run_continues() {
        let setup = Setup::new("printf '1 2\\n3\\n'", 5);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "error: 1 2: template pr takes 1 param (number), got 2",
                "added zpr-3",
                "prs: 0 retired, 1 added, 0 skipped, 1 error",
            ]
        );
        assert_eq!(fed.code, LINE_ERRORS_EXIT);
    }

    #[test]
    fn a_task_whose_member_name_breaks_the_rule_is_an_error_and_the_run_continues() {
        let long = "1".repeat(29);
        let setup = Setup::new(&format!("printf 'LH-1\\n{long}\\n3\\n'"), 1);
        let errors = [
            "error: LH-1: name: \"zpr-LH-1\" must match [a-z][a-z0-9_-]{0,31}".to_string(),
            format!("error: {long}: name: \"zpr-{long}\" must match [a-z][a-z0-9_-]{{0,31}}"),
        ];

        for (dry_run, added, summary) in [
            (
                true,
                "would add zpr-3 (template pr)",
                "prs: 0 would retire, 1 would add, 0 skipped, 2 errors",
            ),
            (
                false,
                "added zpr-3",
                "prs: 0 retired, 1 added, 0 skipped, 2 errors",
            ),
        ] {
            let herdr = herdr();
            let mut ledger = MemLedger::default();

            let fed = setup.feed(&herdr, &mut ledger, dry_run).unwrap();

            assert_eq!(fed.lines[..2], errors);
            assert_eq!(fed.lines[2..], [added, summary]);
            assert_eq!(fed.code, 1);
            assert_eq!(herdr.started().len(), usize::from(!dry_run));
        }
    }

    #[test]
    fn a_task_whose_member_name_breaks_the_rule_is_not_claimable() {
        let setup = Setup::new("true", 5);
        let paths = setup.paths();
        let queue = crate::herd::queue(&paths, "prs").unwrap();

        let names = claimable(
            &MemLedger::default(),
            &paths,
            &queue,
            "prs",
            &[],
            "LH-1\n2\n",
        );

        assert_eq!(names.unwrap().names, ["zpr-2"]);
    }

    #[test]
    fn a_malformed_line_with_another_error_exits_1() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        let mut herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        herdr.fail_close_tab = true;
        setup.tasks("1 2\n");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines.last().unwrap(),
            "prs: 1 retired, 0 added, 0 skipped, 2 errors"
        );
        assert_eq!(fed.code, 1);
    }

    #[test]
    fn a_broken_template_is_not_a_bad_line_and_exits_1() {
        let setup = Setup::new("echo 1", 5);
        let herd = setup.config.path().join("herds/prs.toml");
        let toml = fs::read_to_string(&herd).unwrap();
        fs::write(
            &herd,
            toml.replace(
                "prompt = \"review {number}\"",
                "prompt_file = \"missing.md\"",
            ),
        )
        .unwrap();

        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();

        assert!(fed.lines[0].starts_with("error: 1: "), "{:?}", fed.lines);
        assert!(fed.lines[0].contains("prompt_file"), "{:?}", fed.lines);
        assert_eq!(fed.lines[1], "prs: 0 retired, 0 added, 0 skipped, 1 error");
        assert_eq!(fed.code, 1);
    }

    #[test]
    fn a_malformed_line_then_a_blocked_spawn_exits_blocked() {
        use crate::herdr::fake::Startup;
        let setup = Setup::new("printf '1 2\\n3\\n'", 5);
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedForever;

        let fed = setup
            .feed(&herdr, &mut MemLedger::default(), false)
            .unwrap();

        assert_eq!(
            fed.lines.last().unwrap(),
            "prs: 0 retired, 1 added, 0 skipped, 1 error"
        );
        assert_eq!(fed.code, BLOCKED_EXIT);
    }

    #[test]
    fn a_malformed_line_then_a_failed_spawn_exits_1() {
        use crate::herdr::fake::Startup;
        let setup = Setup::new("printf '1 2\\n3\\n'", 5);
        let mut herdr = herdr();
        herdr.startup = Startup::Fails;

        let fed = setup
            .feed(&herdr, &mut MemLedger::default(), false)
            .unwrap();

        assert_eq!(
            fed.lines.last().unwrap(),
            "prs: 0 retired, 0 added, 0 skipped, 2 errors"
        );
        assert_eq!(fed.code, 1);
    }

    #[test]
    fn a_spawn_warning_is_passed_on_under_its_member() {
        let setup = Setup::new("printf '1\\n'", 1);
        let mut herdr = herdr();
        herdr.session_after_gets = 1;
        herdr.agent_get_fails_after_start = true;

        let fed = setup
            .feed(&herdr, &mut MemLedger::default(), false)
            .unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "warning: zpr-1: could not read its session from herdr: herdr agent get zpr-1 failed; \
                 the Stop hook records it at the member's first stop",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
    }

    #[test]
    fn the_source_runs_in_the_herds_repo() {
        let setup = Setup::new("cat tasks", 5);
        fs::write(setup.repo.path().join("tasks"), "4\n").unwrap();
        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();
        assert_eq!(fed.lines[0], "added zpr-4");
    }

    #[test]
    fn a_failing_source_spawns_nothing() {
        let setup = Setup::new("echo 1; echo boom >&2; exit 2", 5);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let err = setup.feed(&herdr, &mut ledger, false).unwrap_err();
        let err = format!("{err:#}");
        assert_eq!(
            err,
            "source: \"echo 1; echo boom >&2; exit 2\" failed (exit status: 2): boom"
        );
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn an_unreachable_herdr_spawns_nothing() {
        let setup = Setup::new("echo 1", 5);
        let mut herdr = herdr();
        herdr.unreachable = true;
        let mut ledger = MemLedger::default();
        let err = setup.feed(&herdr, &mut ledger, false).unwrap_err();
        assert_eq!(format!("{err:#}"), "herdr: herdr server not running");
        assert!(ledger.0.is_empty());
    }

    /// A herd `prs` from `Setup::new` whose `[worker]` is `worker`.
    fn worker_setup(source: &str, worker: &str) -> Setup {
        let setup = Setup::new(source, 5);
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap() + &format!("[worker]\n{worker}\n");
        fs::write(file, herd).unwrap();
        setup
    }

    fn sandbox_unavailable(
        repo: &Path,
    ) -> std::result::Result<crate::sandbox::Sockets, crate::sandbox::Unavailable> {
        Err(crate::sandbox::Unavailable {
            why: format!("bubblewrap isn't installed, seen from {}", repo.display()),
            fix: "install bubblewrap".into(),
        })
    }

    /// A herd `prs` on a repo with an origin, whose `.gitattributes` marks
    /// `*.psd` lockable, holding `art/a.psd` and `art/b.psd`. Template `pr`
    /// branches to `feat/{number}` and reads each task's card from
    /// `card-<number>` in the main checkout.
    struct Locking {
        setup: Setup,
        _root: tempfile::TempDir,
        repo: PathBuf,
        home: tempfile::TempDir,
    }

    impl Locking {
        fn new(tasks: &str) -> Locking {
            let setup = Setup::new("cat tasks", 5);
            let root = tempfile::tempdir().unwrap();
            let repo = crate::worktree::testing::repo_with_origin(root.path());
            fs::create_dir_all(repo.join("art")).unwrap();
            fs::write(repo.join(".gitattributes"), "*.psd lockable\n").unwrap();
            fs::write(repo.join("art/a.psd"), "a").unwrap();
            fs::write(repo.join("art/b.psd"), "b").unwrap();
            fs::write(repo.join("readme.txt"), "r").unwrap();
            let git = crate::worktree::testing::git_in;
            git(&repo, &["add", "."]);
            git(
                &repo,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "--quiet",
                    "-m",
                    "art",
                ],
            );
            git(&repo, &["push", "--quiet", "origin", "main"]);
            fs::write(repo.join("tasks"), tasks).unwrap();
            let file = setup.config.path().join("herds/prs.toml");
            let herd = fs::read_to_string(&file).unwrap().replace(
                &format!("repo = {:?}\n", setup.repo.path().display().to_string()),
                &format!("repo = {repo:?}\n"),
            );
            let herd = herd.replace(
                "[queue]",
                "branch = \"feat/{number}\"\nlocks = \"cat card-{number}\"\n[queue]",
            );
            fs::write(file, herd).unwrap();
            Locking {
                setup,
                _root: root,
                repo,
                home: tempfile::tempdir().unwrap(),
            }
        }

        fn card(&self, number: &str, text: &str) {
            fs::write(self.repo.join(format!("card-{number}")), text).unwrap();
        }

        fn paths(&self) -> Paths {
            Paths {
                home: self.home.path().to_path_buf(),
                ..self.setup.paths()
            }
        }

        fn feed(&self, herdr: &FakeHerdr, ledger: &mut MemLedger, lfs: &FakeUser) -> Fed {
            let req = FeedRequest {
                lfs,
                ..self.setup.request(false, None)
            };
            feed(herdr, ledger, &self.paths(), &req, Some("w1")).unwrap()
        }

        fn recorded(&self, lfs: &FakeUser) -> Vec<(String, String)> {
            crate::lfs_lock::LockLedger::of(&self.paths().state, lfs)
                .unwrap()
                .held()
                .unwrap()
                .into_iter()
                .map(|h| (h.path.clone(), h.holder()))
                .collect()
        }
    }

    fn server_holders(server: &FakeLfs) -> Vec<(String, String)> {
        server
            .locks()
            .into_iter()
            .map(|l| (l.path, l.owner))
            .collect()
    }

    #[test]
    fn a_cards_locks_are_taken_and_recorded_before_its_member_starts() {
        let locking = Locking::new("1\n");
        locking.card("1", "## Goal\nedit art\n\nlocks: art/*.psd\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert_eq!(
            fed.lines,
            [
                "locked for zpr-1: art/a.psd, art/b.psd",
                "added zpr-1",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ],
            "{:?}",
            fed.lines
        );
        assert_eq!(
            server_holders(&server),
            [
                ("art/a.psd".into(), "me".into()),
                ("art/b.psd".into(), "me".into())
            ]
        );
        assert_eq!(
            locking.recorded(&me),
            [
                ("art/a.psd".into(), "prs/zpr-1".into()),
                ("art/b.psd".into(), "prs/zpr-1".into())
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_card_refused_a_lock_spawns_nothing_and_releases_what_it_took() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd, art/b.psd\n");
        let server = FakeLfs::new("o");
        server.as_user("them").lock("art/b.psd").unwrap();
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert_eq!(
            fed.lines,
            [
                "skipped: zpr-1 waits on a lock: art/b.psd is held by them since \
                 2026-12-17T10:00:01Z",
                "prs: 0 retired, 0 added, 1 skipped, 0 errors"
            ]
        );
        assert_eq!(
            server_holders(&server),
            [("art/b.psd".into(), "them".into())]
        );
        assert_eq!(locking.recorded(&me), []);
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_card_whose_take_found_the_ledger_busy_is_said_to_be_retried_next_feed() {
        let busy = anyhow!("timed out").context(crate::lfs_lock::Busy);

        assert_eq!(
            take_failed("1", &busy),
            "error: 1: locks: another take or release of this repo's LFS locks is in progress: \
             timed out; the card is retried next feed"
        );
        assert_eq!(take_failed("1", &anyhow!("500")), "error: 1: locks: 500");
    }

    #[test]
    fn a_card_whose_lock_failed_is_taken_again_by_the_next_feed() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let (herdr, mut ledger) = (herdr(), MemLedger::default());
        server.fail_lock("art/a.psd");

        let failed = locking.feed(&herdr, &mut ledger, &me);
        server.unfail_lock("art/a.psd");
        locking.feed(&herdr, &mut ledger, &me);

        let said = failed.lines.join("\n");
        assert!(said.contains("error: 1: locks: 500: lock"), "{said}");
        assert_eq!(server_holders(&server), [("art/a.psd".into(), "me".into())]);
    }

    #[test]
    fn a_card_refused_a_lock_waits_and_the_next_feed_asks_no_server() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        let server = FakeLfs::new("o");
        server.as_user("them").lock("art/a.psd").unwrap();
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        let asked = server.calls().len();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert_eq!(
            fed.lines,
            [
                "skipped: zpr-1 waits on a lock: art/a.psd is held by them since \
                 2026-12-17T10:00:01Z",
                "prs: 0 retired, 0 added, 1 skipped, 0 errors"
            ]
        );
        assert_eq!(server.calls().len(), asked);
        assert!(herdr.tabs().is_empty());
        let waits = crate::lock_wait::LockWaits::of(&locking.paths(), "prs")
            .all()
            .unwrap();
        assert_eq!(
            waits
                .iter()
                .map(|w| (w.name.as_str(), w.path.as_str(), w.retry.as_deref()))
                .collect::<Vec<_>>(),
            [("zpr-1", "art/a.psd", None)]
        );
    }

    #[test]
    fn a_card_waiting_on_a_lock_is_not_claimable() {
        let locking = Locking::new("1\n2\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.card("2", "## Goal\nno binary files\n");
        let server = FakeLfs::new("o");
        server.as_user("them").lock("art/a.psd").unwrap();
        let me = server.as_user("me");
        let ledger = MemLedger::default();
        let paths = locking.paths();
        let queue = queue(&paths, "prs").unwrap();
        locking.feed(&herdr(), &mut MemLedger::default(), &me);

        let found = claimable(&ledger, &paths, &queue, "prs", &[], "1\n2\n").unwrap();

        assert_eq!(found.names, ["zpr-2"]);
        assert_eq!(found.count, 1);
    }

    #[test]
    fn a_second_card_on_a_file_the_first_member_holds_waits() {
        let locking = Locking::new("1\n2\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.card("2", "locks: art/a.psd\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(
            fed.lines[2].starts_with(
                "skipped: zpr-2 waits on a lock: art/a.psd is held by prs/zpr-1 since "
            ),
            "{:?}",
            fed.lines
        );
        assert_eq!(fed.lines[1], "added zpr-1");
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_malformed_locks_line_is_warned_about_and_its_card_skipped() {
        let locking = Locking::new("1\n2\n");
        locking.card("1", "Locks: art/a.psd\n");
        locking.card("2", "locks: art/*.umap\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert_eq!(
            fed.lines,
            [
                "warning: 1: malformed locks line: Locks: art/a.psd; skipped",
                "warning: 2: art/*.umap names no path .gitattributes marks lockable; skipped",
                "prs: 0 retired, 0 added, 2 skipped, 0 errors"
            ]
        );
        assert_eq!(server.calls(), Vec::<String>::new());
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_card_without_a_locks_line_spawns_as_before_and_asks_no_lock_server() {
        let locking = Locking::new("1\n");
        locking.card("1", "## Goal\nno binary files\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ]
        );
        assert_eq!(server.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_dry_run_names_the_locks_a_card_would_take_and_takes_none() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/b.psd, art/a.psd\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let req = FeedRequest {
            lfs: &me,
            ..locking.setup.request(true, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &locking.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(
            fed.lines[0],
            "would add zpr-1 (template pr), locking art/a.psd, art/b.psd"
        );
        assert_eq!(server.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_member_that_doesnt_start_has_its_cards_locks_released() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        let file = locking.setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file)
            .unwrap()
            .replace("[queue]", "[worker]\nsandbox = \"require\"\n[queue]");
        fs::write(file, herd).unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let req = FeedRequest {
            lfs: &me,
            sandbox: sandbox_unavailable,
            ..locking.setup.request(false, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &locking.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        assert!(
            fed.lines[1].starts_with("not started: 1: "),
            "{:?}",
            fed.lines
        );
        let probed = format!("seen from {}", locking.repo.display());
        assert!(fed.lines[1].contains(&probed), "{:?}", fed.lines);
        assert_eq!(server.locks(), []);
        assert_eq!(locking.recorded(&me), []);
    }

    #[test]
    fn a_member_recorded_before_its_spawn_failed_keeps_its_cards_locks() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let mut herdr = herdr();
        herdr.fail_prompt = true;
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(
            fed.lines[1].starts_with("error: 1: prompt: "),
            "{:?}",
            fed.lines
        );
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(server_holders(&server), [("art/a.psd".into(), "me".into())]);
        assert_eq!(
            locking.recorded(&me),
            [("art/a.psd".into(), "prs/zpr-1".into())]
        );
    }

    #[test]
    fn the_clone_catches_up_with_what_reached_the_default_branch_while_locking() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        let server = FakeLfs::new("o");
        let pusher = locking.repo.clone();
        server.on_lock(move || {
            let git = crate::worktree::testing::git_in;
            fs::write(pusher.join("art/a.psd"), "edited before the lock").unwrap();
            git(
                &pusher,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "--quiet",
                    "-am",
                    "late",
                ],
            );
            git(&pusher, &["push", "--quiet", "origin", "main"]);
        });
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert_eq!(fed.lines[1], "added zpr-1", "{:?}", fed.lines);
        let worktree = ledger.0["zpr-1"].worktree.clone().unwrap();
        assert_eq!(
            fs::read_to_string(worktree.join("art/a.psd")).unwrap(),
            "edited before the lock"
        );
    }

    impl Locking {
        /// Gives template `pr` done and merged checks testing for
        /// `done-<n>` and `merged-<n>` in the repo, and `after_merge`, a
        /// TOML array, when it is set.
        fn checks(&self, after_merge: Option<&str>) {
            let file = self.setup.config.path().join("herds/prs.toml");
            let mut herd = fs::read_to_string(&file).unwrap().replace(
                "[queue]",
                "done = \"test -f done-{number}\"\nmerged = \"test -f merged-{number}\"\n[queue]",
            );
            if let Some(commands) = after_merge {
                herd = format!("after_merge = {commands}\n{herd}");
            }
            fs::write(file, herd).unwrap();
        }

        fn touch(&self, file: &str) {
            fs::write(self.repo.join(file), "").unwrap();
        }

        /// The text of each question in herd `prs`'s lock mailbox.
        fn questions(&self) -> Vec<String> {
            let name = crate::lfs_lock::mailbox("prs");
            let mailbox = self
                .setup
                .config
                .path()
                .join(format!("reports/{name}/mailbox.jsonl"));
            let Ok(text) = fs::read_to_string(mailbox) else {
                return vec![];
            };
            text.lines()
                .filter_map(|line| match serde_json::from_str(line).unwrap() {
                    Entry {
                        body: Body::Question { text },
                        ..
                    } => Some(text),
                    _ => None,
                })
                .collect()
        }
    }

    /// `name`'s checkout, given a commit changing `file`.
    fn commit_in_checkout(ledger: &MemLedger, name: &str, file: &str) {
        let checkout = ledger.0[name].worktree.clone().unwrap();
        fs::write(checkout.join(file), "edited").unwrap();
        crate::worktree::testing::git_in(
            &checkout,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "-am",
                "edit",
            ],
        );
    }

    #[test]
    fn after_merge_unlocks_the_merged_members_locks() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.checks(Some(r#"["true"]"#));
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        locking.touch("merged-1");

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(
            fed.lines
                .contains(&"unlocked for zpr-1: art/a.psd".to_string()),
            "{:?}",
            fed.lines
        );
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(server.locks(), []);
        assert_eq!(locking.recorded(&me), []);
    }

    #[test]
    fn reaping_a_merged_member_unlocks_its_locks() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd, art/b.psd\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        commit_in_checkout(&ledger, "zpr-1", "art/a.psd");
        locking.touch("merged-1");
        locking.touch("done-1");

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        assert!(
            fed.lines
                .contains(&"unlocked for zpr-1: art/a.psd, art/b.psd".to_string()),
            "{:?}",
            fed.lines
        );
        assert_eq!(server.locks(), []);
        assert_eq!(locking.recorded(&me), []);
    }

    #[test]
    fn reaping_a_dead_member_with_unmerged_commits_on_a_locked_path_asks_and_keeps_that_lock() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd, art/b.psd\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        commit_in_checkout(&ledger, "zpr-1", "art/a.psd");
        locking.touch("done-1");

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        assert!(
            fed.lines
                .contains(&"unlocked for zpr-1: art/b.psd".to_string()),
            "{:?}",
            fed.lines
        );
        assert!(
            fed.lines
                .iter()
                .any(|l| l.starts_with("question: zpr-1's unmerged commits touch art/a.psd")),
            "{:?}",
            fed.lines
        );
        assert_eq!(server_holders(&server), [("art/a.psd".into(), "me".into())]);
        assert_eq!(
            locking.recorded(&me),
            [("art/a.psd".into(), "prs/zpr-1".into())]
        );
        let questions = locking.questions();
        assert_eq!(questions.len(), 1);
        assert!(questions[0].contains("art/a.psd"));
    }

    #[test]
    fn reaping_a_dead_member_with_no_unmerged_commits_on_its_locked_paths_unlocks_them() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        locking.touch("done-1");

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        assert_eq!(server.locks(), [], "{:?}", fed.lines);
        assert_eq!(locking.questions(), Vec::<String>::new());
    }

    #[test]
    fn a_failed_unlock_is_retried_each_feed_and_asked_about_after_the_third_failure() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.checks(Some(r#"["true"]"#));
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        server.fail_unlock("L1");
        locking.touch("merged-1");

        let first = locking.feed(&herdr, &mut ledger, &me);
        let second = locking.feed(&herdr, &mut ledger, &me);

        let failed = |fed: &Fed| {
            fed.lines
                .iter()
                .any(|l| l.contains("unlock art/a.psd (L1) failed"))
        };
        assert!(failed(&first), "{:?}", first.lines);
        assert!(failed(&second), "{:?}", second.lines);
        assert_eq!(locking.questions(), Vec::<String>::new());

        let third = locking.feed(&herdr, &mut ledger, &me);

        assert!(failed(&third), "{:?}", third.lines);
        let questions = locking.questions();
        assert_eq!(questions.len(), 1, "{:?}", third.lines);
        assert!(questions[0].contains("failed 3 times"));

        server.unfail_unlock("L1");
        let fourth = locking.feed(&herdr, &mut ledger, &me);

        assert!(
            fourth
                .lines
                .contains(&"unlocked for zpr-1: art/a.psd".to_string()),
            "{:?}",
            fourth.lines
        );
        assert_eq!(locking.recorded(&me), []);
    }

    #[test]
    fn a_failed_unlock_left_as_the_herds_last_worker_retires_is_asked_about_once() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        server.fail_unlock("L1");
        locking.touch("merged-1");
        locking.touch("done-1");

        let last = locking.feed(&herdr, &mut ledger, &me);

        assert!(ledger.0["zpr-1"].retired, "{:?}", last.lines);
        let questions = locking.questions();
        assert_eq!(questions.len(), 1, "{:?}", last.lines);
        assert!(questions[0].contains("zpr-1"), "{questions:?}");
        assert!(questions[0].contains("art/a.psd (L1)"), "{questions:?}");
        assert!(
            last.lines.contains(&format!("question: {}", questions[0])),
            "{:?}",
            last.lines
        );

        locking.feed(&herdr, &mut ledger, &me);
        assert_eq!(locking.questions(), questions, "asked again as drained");

        for _ in 0..3 {
            locking.feed(&herdr, &mut ledger, &me);
        }

        let all = locking.questions();
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all[1].contains("art/a.psd (L1) failed 3 times"), "{all:?}");
    }

    #[test]
    fn a_failed_unlock_of_the_last_worker_is_not_asked_about_by_the_feed_that_spawns_the_next() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.card("2", "no binary files\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        server.fail_unlock("L1");
        locking.touch("merged-1");
        locking.touch("done-1");
        fs::write(locking.repo.join("tasks"), "2\n").unwrap();

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        assert!(!ledger.0["zpr-2"].retired, "{:?}", fed.lines);
        assert_eq!(locking.questions(), Vec::<String>::new());
    }

    #[test]
    fn a_reap_sent_to_another_host_says_whether_its_feed_spawned() {
        for (tasks, spawned) in [("", None), ("2\n", Some(true))] {
            let setup = Setup::after_merge(r#"["true"]"#, "");
            let mut done = on_laptop("zpr-1");
            done.after_merge = Some(AfterMerge::Noted);
            let mut ledger = ledger(&[done]);
            setup.tasks(tasks);
            setup.touch("merged-1");
            setup.touch("done-1");
            let hosts = Hosts::answering(0, "retired zpr-1; tab closed");

            let fed = setup.feed_reaching(&herdr(), &mut ledger, &hosts);

            let requests = hosts.requests();
            assert_eq!(requests.len(), 1, "{:?}", fed.lines);
            let body = requests[0].2.body();
            assert_eq!(body["verb"], "reap");
            assert_eq!(body["spawned"].as_bool(), spawned, "{:?}", fed.lines);
        }
    }

    #[test]
    fn a_late_merged_check_that_is_false_or_errors_leaves_the_kept_lock() {
        for (broken, warned) in [(false, false), (true, true)] {
            let locking = Locking::new("1\n");
            locking.card("1", "locks: art/a.psd\n");
            locking.checks(None);
            let file = locking.setup.config.path().join("herds/prs.toml");
            let herd = fs::read_to_string(&file).unwrap().replace(
                "merged = \"test",
                "merged = \"echo >> checked; test -f broken && exit 2; test",
            );
            fs::write(file, herd).unwrap();
            let server = FakeLfs::new("o");
            let me = server.as_user("me");
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            locking.feed(&herdr, &mut ledger, &me);
            commit_in_checkout(&ledger, "zpr-1", "art/a.psd");
            locking.touch("done-1");
            locking.feed(&herdr, &mut ledger, &me);
            assert!(ledger.0["zpr-1"].retired);
            let kept = locking.recorded(&me);
            assert_eq!(kept.len(), 1);
            if broken {
                locking.touch("broken");
            }
            fs::remove_file(locking.repo.join("checked")).unwrap();

            let late = locking.feed(&herdr, &mut ledger, &me);

            assert!(
                locking.repo.join("checked").exists(),
                "the late merged check never ran: {:?}",
                late.lines
            );
            assert_eq!(
                late.lines
                    .iter()
                    .any(|l| l == "warning: late merged check failed zpr-1 (retired): exit 2"),
                warned,
                "{:?}",
                late.lines
            );
            assert_eq!(locking.recorded(&me), kept, "broken: {broken}");
            assert_eq!(server.locks().len(), 1, "broken: {broken}");
            assert!(
                !server.calls().iter().any(|c| c.starts_with("unlock")),
                "{:?}",
                server.calls()
            );
        }
    }

    #[test]
    fn a_failed_unlock_is_not_asked_about_while_the_herd_has_another_worker() {
        let locking = Locking::new("1\n2\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.card("2", "no binary files\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        server.fail_unlock("L1");
        locking.touch("merged-1");
        locking.touch("done-1");

        let fed = locking.feed(&herdr, &mut ledger, &me);

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        assert_eq!(locking.questions(), Vec::<String>::new());
    }

    #[test]
    fn a_late_merge_unlocks_the_locks_kept_over_unmerged_work() {
        for after_merge in [Some(r#"["true"]"#), None] {
            let locking = Locking::new("1\n");
            locking.card("1", "locks: art/a.psd\n");
            locking.checks(after_merge);
            let server = FakeLfs::new("o");
            let me = server.as_user("me");
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            locking.feed(&herdr, &mut ledger, &me);
            commit_in_checkout(&ledger, "zpr-1", "art/a.psd");
            locking.touch("done-1");
            locking.feed(&herdr, &mut ledger, &me);
            assert_eq!(server.locks().len(), 1, "{after_merge:?}");
            locking.touch("merged-1");

            let late = locking.feed(&herdr, &mut ledger, &me);

            assert!(
                late.lines
                    .contains(&"unlocked for zpr-1: art/a.psd".to_string()),
                "{after_merge:?} {:?}",
                late.lines
            );
            assert_eq!(server.locks(), [], "{after_merge:?}");
            assert_eq!(locking.recorded(&me), [], "{after_merge:?}");
            assert_eq!(
                late.lines.iter().any(|l| l.contains("after_merge")),
                after_merge.is_some(),
                "{:?}",
                late.lines
            );
        }
    }

    #[test]
    fn a_dry_run_leaves_a_late_merges_locks() {
        let locking = Locking::new("1\n");
        locking.card("1", "locks: art/a.psd\n");
        locking.checks(None);
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        locking.feed(&herdr, &mut ledger, &me);
        commit_in_checkout(&ledger, "zpr-1", "art/a.psd");
        locking.touch("done-1");
        locking.feed(&herdr, &mut ledger, &me);
        locking.touch("merged-1");
        let dry = FeedRequest {
            lfs: &me,
            ..locking.setup.request(true, None)
        };

        feed(&herdr, &mut ledger, &locking.paths(), &dry, Some("w1")).unwrap();

        assert_eq!(server.locks().len(), 1);
    }

    #[test]
    fn a_required_worker_its_sandbox_refuses_is_not_started_and_the_feed_goes_on() {
        let setup = worker_setup("printf '1\\n2\\n'", "sandbox = \"require\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(false, None)
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        let refused = |n: &str| {
            format!(
                "not started: {n}: zpr-{n} can't start sandboxed: it has no worktree of its own, \
                 and its sandbox won't open the main checkout; give herd prs's template pr a \
                 branch, or set [worker] sandbox = \"prefer\" in herd prs to start it \
                 unsandboxed"
            )
        };
        assert_eq!(
            fed.lines,
            [
                refused("1"),
                refused("2"),
                "prs: 0 retired, 0 added, 0 skipped, 2 errors".to_string()
            ]
        );
        assert_eq!(fed.code, 1);
        assert!(ledger.0.is_empty());
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_credentials_herds_worker_with_its_sandbox_off_is_not_fed_nor_said_to_be() {
        for dry_run in [false, true] {
            let setup = worker_setup(
                "printf '1\\n'",
                "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"",
            );
            let herdr = herdr();
            let mut ledger = MemLedger::default();

            let fed = feed(
                &herdr,
                &mut ledger,
                &setup.paths(),
                &setup.request(dry_run, None),
                Some("w1"),
            )
            .unwrap();

            let verb = if dry_run {
                "would not start"
            } else {
                "not started"
            };
            assert_eq!(
                fed.lines[0],
                format!(
                    "{verb}: 1: zpr-1 can't start with merge_guard = \"credentials\": its \
                     workers must run sandboxed, or it could have one merge or force-push as \
                     you, and [worker] sandbox is \"off\", not \"require\"; run loopherd herd \
                     set prs worker.sandbox '\"require\"', or loopherd herd set prs \
                     lead.merge_guard '\"hook\"'"
                ),
                "{dry_run}"
            );
            assert_eq!(fed.code, 1, "{dry_run}");
            assert!(ledger.0.is_empty(), "{dry_run}");
            assert!(herdr.tabs().is_empty(), "{dry_run}");
        }
    }

    #[test]
    fn a_dry_run_says_a_required_worker_its_sandbox_refuses_would_not_start() {
        let setup = worker_setup("printf '1\\n'", "sandbox = \"require\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(true, None)
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would not start: 1: zpr-1 can't start sandboxed: it has no worktree of its own, \
                 and its sandbox won't open the main checkout; give herd prs's template pr a \
                 branch, or set [worker] sandbox = \"prefer\" in herd prs to start it \
                 unsandboxed",
                "prs: 0 would retire, 0 would add, 0 skipped, 1 error",
            ]
        );
        assert!(!setup.config.path().join("sandbox").exists());
    }

    #[test]
    fn a_dry_run_says_a_required_worker_the_users_settings_loosen_would_not_start() {
        let setup = Setup::new("printf '1\\n'", 5);
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap().replace(
            &format!("repo = {:?}\n", setup.repo.path().display().to_string()),
            &format!("repo = {repo:?}\n"),
        );
        let herd = herd.replace(
            "[queue]",
            "branch = \"feat/{number}\"\n[worker]\nsandbox = \"require\"\n[queue]",
        );
        fs::write(file, herd).unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::create_dir(home.path().join(".claude")).unwrap();
        fs::write(
            home.path().join(".claude/settings.json"),
            r#"{"sandbox":{"excludedCommands":["docker"]}}"#,
        )
        .unwrap();
        let paths = Paths {
            home: home.path().to_path_buf(),
            ..setup.paths()
        };
        let req = FeedRequest {
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            ..setup.request(true, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &paths,
            &req,
            Some("w1"),
        )
        .unwrap();

        assert!(
            fed.lines[0].starts_with(
                "would not start: 1: zpr-1 can't start sandboxed: your Claude settings loosen \
                 its sandbox: "
            ),
            "{:?}",
            fed.lines
        );
        assert!(fed.lines[0].contains("excludedCommands"), "{:?}", fed.lines);
        assert!(!setup.config.path().join("sandbox").exists());
    }

    #[test]
    fn a_dry_run_says_a_required_worker_the_main_checkouts_local_settings_loosen_would_not_start() {
        let setup = Setup::new("printf '1\\n'", 5);
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap().replace(
            &format!("repo = {:?}\n", setup.repo.path().display().to_string()),
            &format!("repo = {repo:?}\n"),
        );
        let herd = herd.replace(
            "[queue]",
            "branch = \"feat/{number}\"\n[worker]\nsandbox = \"require\"\n[queue]",
        );
        fs::write(file, herd).unwrap();
        let local = repo.join(".claude/settings.local.json");
        fs::create_dir(local.parent().unwrap()).unwrap();
        fs::write(&local, r#"{"permissions": {"allow": ["Write"]}}"#).unwrap();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: home.path().to_path_buf(),
            ..setup.paths()
        };
        let req = FeedRequest {
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            ..setup.request(true, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &paths,
            &req,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(
            fed.lines[0],
            format!(
                "would not start: 1: zpr-1 can't start sandboxed: your Claude settings loosen \
                 its sandbox: {}: permissions.allow opens Write to writes; remove those, or set \
                 [worker] sandbox = \"prefer\" in herd prs to start it with them as warnings",
                local.display()
            )
        );
    }

    #[test]
    fn a_lead_named_worker_is_refused_in_an_off_herd_by_a_dry_run_and_a_feed() {
        let setup = Setup::new("printf 'b\\n'", 5);
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file)
            .unwrap()
            .replace("name = \"zpr-{number}\"", "name = \"lead-{number}\"");
        fs::write(file, herd).unwrap();
        let refused = "lead-b can't start as a worker: lead-* names are herd leads', whose \
                       sandbox files a worker's would replace or be taken for; give herd prs's \
                       template pr another name";
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let dry = setup.feed(&herdr, &mut ledger, true).unwrap();
        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(dry.lines[0], format!("would not start: b: {refused}"));
        assert_eq!(fed.lines[0], format!("not started: b: {refused}"));
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_dry_run_still_says_would_add_for_a_preferred_worker_its_sandbox_cant_start() {
        let setup = worker_setup("printf '1\\n'", "sandbox = \"prefer\"");
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(true, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(fed.lines[0], "would add zpr-1 (template pr)");
    }

    /// Trust recorded for a clone at `<root>/gone`, since removed, and for
    /// the human's own `/w/mine`, unrecorded.
    fn trust_left_for_a_gone_clone(paths: &Paths, root: &Path) -> String {
        let gone = root.canonicalize().unwrap().join("gone");
        let gone = gone.to_str().unwrap().to_string();
        fs::write(
            paths.state.join("trusted.json"),
            serde_json::json!([gone]).to_string(),
        )
        .unwrap();
        let projects = serde_json::json!({"projects": {
            &gone: {"hasTrustDialogAccepted": true},
            "/w/mine": {"hasTrustDialogAccepted": true},
        }});
        fs::write(&paths.claude_json, projects.to_string()).unwrap();
        gone
    }

    fn trusted(paths: &Paths) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(&paths.claude_json).unwrap()).unwrap()
    }

    #[test]
    fn each_feed_removes_trust_left_for_a_gone_clone_and_a_dry_run_leaves_it() {
        let setup = Setup::new("true", 1);
        let root = tempfile::tempdir().unwrap();
        let paths = setup.paths();
        let gone = trust_left_for_a_gone_clone(&paths, root.path());
        let herdr = herdr();

        setup.feed(&herdr, &mut MemLedger::default(), true).unwrap();
        assert_eq!(
            trusted(&paths)["projects"][&gone]["hasTrustDialogAccepted"],
            true
        );

        setup
            .feed(&herdr, &mut MemLedger::default(), false)
            .unwrap();
        let projects = &trusted(&paths)["projects"];
        assert!(projects.get(&gone).is_none(), "{projects}");
        assert_eq!(projects["/w/mine"]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn a_feed_removes_trust_an_exiting_claude_puts_back_after_its_clones_revoke() {
        let setup = Setup::new("true", 1);
        let root = tempfile::tempdir().unwrap();
        let paths = setup.paths();
        let clone = root.path().canonicalize().unwrap().join("clone");
        fs::create_dir(&clone).unwrap();
        fs::write(
            &paths.claude_json,
            r#"{"projects": {"/w/mine": {"hasTrustDialogAccepted": true}}}"#,
        )
        .unwrap();
        let trust = crate::trust::Trust::of(&paths);
        trust.grant(&clone).unwrap();
        let read_earlier = fs::read_to_string(&paths.claude_json).unwrap();
        fs::remove_dir(&clone).unwrap();
        trust.revoke(&clone).unwrap();
        let key = clone.to_str().unwrap();
        assert!(trusted(&paths)["projects"].get(key).is_none());

        fs::write(&paths.claude_json, read_earlier).unwrap();
        setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();

        let projects = &trusted(&paths)["projects"];
        assert!(projects.get(key).is_none(), "{projects}");
        assert_eq!(projects["/w/mine"]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn a_paused_feed_still_removes_trust_left_for_a_gone_clone() {
        let setup = Setup::new("true", 1);
        let root = tempfile::tempdir().unwrap();
        let paths = setup.paths();
        let gone = trust_left_for_a_gone_clone(&paths, root.path());
        fs::create_dir_all(&paths.paused).unwrap();
        fs::write(paths.paused.join("prs"), "").unwrap();

        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();

        assert!(
            fed.lines.iter().any(|l| l.contains("paused")),
            "{:?}",
            fed.lines
        );

        assert!(trusted(&paths)["projects"].get(&gone).is_none());
    }

    #[test]
    fn trust_that_cant_be_cleaned_warns_and_the_feed_goes_on() {
        let setup = Setup::new("true", 1);
        let root = tempfile::tempdir().unwrap();
        let paths = setup.paths();
        trust_left_for_a_gone_clone(&paths, root.path());
        fs::write(&paths.claude_json, "not json").unwrap();

        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();

        assert_eq!(fed.code, 0, "{:?}", fed.lines);
        assert!(
            fed.lines
                .iter()
                .any(|l| l.starts_with("warning: Claude's trust in gone clones is left: ")),
            "{:?}",
            fed.lines
        );
    }

    #[test]
    fn a_worker_whose_clone_cant_be_trusted_is_not_started_and_gives_its_slot_back() {
        let setup = Setup::new("printf '1\\n2\\n'", 1);
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap().replace(
            &format!("repo = {:?}\n", setup.repo.path().display().to_string()),
            &format!("repo = {repo:?}\n"),
        );
        let herd = herd.replace(
            "[queue]",
            "branch = \"feat/{number}\"\n[worker]\nsandbox = \"off\"\n[queue]",
        );
        fs::write(file, herd).unwrap();
        let paths = setup.paths();
        fs::write(&paths.claude_json, "not json").unwrap();
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = feed(
            &herdr,
            &mut ledger,
            &paths,
            &setup.request(false, None),
            Some("w1"),
        )
        .unwrap();

        for (line, n) in fed.lines.iter().zip(["1", "2"]) {
            let clone = crate::worktree::worktree_path(&repo, &format!("feat/{n}"));
            assert!(
                line.starts_with(&format!(
                    "not started: {n}: its trust in {} can't be written: ",
                    clone.display()
                )),
                "{:?}",
                fed.lines
            );
        }
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_worker_its_sandbox_refuses_gives_its_slot_back() {
        let setup = Setup::new("printf '1\\n2\\n'", 1);
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap() + "[worker]\nsandbox = \"require\"\n";
        fs::write(file, herd).unwrap();
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(false, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        assert!(
            fed.lines[0].starts_with("not started: 1: "),
            "{:?}",
            fed.lines
        );
        assert!(
            fed.lines[1].starts_with("not started: 2: "),
            "{:?}",
            fed.lines
        );
    }

    #[test]
    fn a_preferred_worker_its_sandbox_refuses_is_fed_unsandboxed_and_flagged() {
        let setup = worker_setup("printf '1\\n'", "sandbox = \"prefer\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(false, None)
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "warning: zpr-1: zpr-1 runs unsandboxed (it has no worktree of its own, and its \
                 sandbox won't open the main checkout); give herd prs's template pr a branch",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(
            ledger.0["zpr-1"].unsandboxed.as_deref(),
            Some("it has no worktree of its own, and its sandbox won't open the main checkout")
        );
        let (mailbox, _) = FileMailboxes::at(&setup.config.path().join("reports"))
            .history("zpr-1")
            .unwrap();
        assert!(
            mailbox.iter().any(|e| e.body
                == crate::report::Body::Note {
                    text: "zpr-1 runs unsandboxed (it has no worktree of its own, and its \
                           sandbox won't open the main checkout); give herd prs's template \
                           pr a branch"
                        .into()
                }),
            "{mailbox:?}"
        );
    }

    #[test]
    fn a_preferred_worker_the_ledger_cant_flag_is_noted_without_the_ledgers_failure() {
        let setup = worker_setup("printf '1\\n'", "sandbox = \"prefer\"");
        let mut ledger = crate::ledger::NoUpdate(MemLedger::default());
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(false, None)
        };

        let fed = feed(&herdr(), &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        let warning = "zpr-1 runs unsandboxed (it has no worktree of its own, and its sandbox \
                       won't open the main checkout); give herd prs's template pr a branch";
        assert!(
            fed.lines.contains(&format!(
                "warning: zpr-1: {warning}; not flagged in the ledger: disk full"
            )),
            "{:?}",
            fed.lines
        );
        let (mailbox, _) = FileMailboxes::at(&setup.config.path().join("reports"))
            .history("zpr-1")
            .unwrap();
        let notes: Vec<_> = (mailbox.iter())
            .filter_map(|e| match &e.body {
                crate::report::Body::Note { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notes, [warning]);
    }

    #[test]
    #[cfg(unix)]
    fn a_preferred_worker_whose_worktree_is_in_claudes_temp_dir_has_the_warning_in_its_mailbox() {
        let base = tempfile::tempdir().unwrap();
        let claude_tmp = base.path().join(crate::test_fakes::claude_uid_dir());
        fs::create_dir_all(&claude_tmp).unwrap();
        let repo = crate::worktree::testing::repo_with_origin(&claude_tmp);
        let setup = Setup::new("printf '1\\n'", 5);
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap().replace(
            &format!("repo = {:?}\n", setup.repo.path().display().to_string()),
            &format!("repo = {repo:?}\n"),
        );
        let herd = herd.replace(
            "[queue]",
            "branch = \"feat/{number}\"\n[worker]\nsandbox = \"prefer\"\n[queue]",
        );
        fs::write(file, herd).unwrap();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths {
            env: crate::test_fakes::claude_tmpdir_env(base.path()),
            home: home.path().to_path_buf(),
            ..setup.paths()
        };
        let req = FeedRequest {
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            ..setup.request(false, None)
        };

        let fed = feed(
            &herdr(),
            &mut MemLedger::default(),
            &paths,
            &req,
            Some("w1"),
        )
        .unwrap();

        let (mailbox, _) = FileMailboxes::at(&setup.config.path().join("reports"))
            .history("zpr-1")
            .unwrap();
        let notes: Vec<_> = (mailbox.iter())
            .filter_map(|e| match &e.body {
                crate::report::Body::Note { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notes.len() == 1
                && notes[0].starts_with(
                    "zpr-1's sandbox can't keep it out of herd prs's other worktrees: its worktree "
                )
                && notes[0].contains(&format!(" is inside {}", claude_tmp.display())),
            "{notes:?} {:?}",
            fed.lines
        );
        assert!(
            fed.lines.contains(&format!("warning: zpr-1: {}", notes[0])),
            "{:?}",
            fed.lines
        );
    }

    #[test]
    fn a_broken_config_toml_doesnt_stop_a_feed_of_sandboxed_workers() {
        let setup = worker_setup("printf '1\\n'", "sandbox = \"prefer\"");
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap() + "[lead]\nprompt = \"go\"\n";
        fs::write(file, herd).unwrap();
        fs::write(crate::herd::config_file(&setup.paths()), "[lead_defaults\n").unwrap();
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = FeedRequest {
            sandbox: sandbox_unavailable,
            ..setup.request(false, None)
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(fed.lines[0], "added zpr-1", "{:?}", fed.lines);
        assert_eq!(fed.code, 0, "{:?}", fed.lines);
    }

    #[test]
    fn a_failed_spawn_stops_the_run_after_that_task() {
        use crate::herdr::fake::Startup;
        let setup = Setup::new("printf '1\\n2\\n'", 5);
        let mut herdr = herdr();
        herdr.startup = Startup::Fails;
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines.len(), 2, "{:?}", fed.lines);
        assert!(
            fed.lines[0].starts_with("error: 1: start: "),
            "{:?}",
            fed.lines
        );
        assert!(fed.lines[0].ends_with("; stopping"), "{:?}", fed.lines);
        assert_eq!(fed.lines[1], "prs: 0 retired, 0 added, 0 skipped, 1 error");
        assert_eq!(fed.code, 1);
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_blocked_spawn_stops_the_run_after_that_task() {
        use crate::herdr::fake::Startup;
        let setup = Setup::new("printf '1\\n2\\n'", 5);
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedForever;
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "added zpr-1");
        assert!(
            fed.lines[1].starts_with("blocked: answer it in pane "),
            "{:?}",
            fed.lines
        );
        assert!(
            fed.lines[1].ends_with("loopherd prompt zpr-1; stopping"),
            "{:?}",
            fed.lines
        );
        assert_eq!(fed.lines[2], "prs: 0 retired, 1 added, 0 skipped, 0 errors");
        assert_eq!(fed.lines.len(), 3);
        assert_eq!(fed.code, 3);
        assert_eq!(ledger.0.keys().collect::<Vec<_>>(), ["zpr-1"]);
    }

    #[test]
    fn a_member_whose_prompt_stays_unsubmitted_is_added_as_an_error_and_stops_the_run() {
        let setup = Setup::new("printf '1\\n2\\n'", 5);
        let herdr = herdr();
        herdr.swallow_enters(4);
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "added zpr-1");
        assert_eq!(
            fed.lines[1],
            "error: zpr-1: zpr-1's prompt is still unsubmitted in its input box after 3 more \
             Enters: press Enter in pane w1:p1; stopping"
        );
        assert_eq!(fed.lines[2], "prs: 0 retired, 1 added, 0 skipped, 1 error");
        assert_eq!(fed.lines.len(), 3);
        assert_eq!(fed.code, 1);
        assert_eq!(ledger.0.keys().collect::<Vec<_>>(), ["zpr-1"]);
    }

    #[test]
    fn a_herdr_error_checking_a_members_prompt_is_reported_as_herdr_and_stops_the_run() {
        let setup = Setup::new("printf '1\\n2\\n'", 5);
        let mut herdr = herdr();
        herdr.swallow_enters(1);
        herdr.fail_visible_text = true;

        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines[1],
            "error: zpr-1: herdr error: checking zpr-1's prompt was submitted: read zpr-1's pane \
             w1:p1 for its prompt: pane read refused; stopping"
        );
        assert_eq!(fed.lines.len(), 3);
        assert_eq!(fed.code, 1);
        assert_eq!(ledger.0.keys().collect::<Vec<_>>(), ["zpr-1"]);
    }

    #[test]
    fn dry_run_reports_what_would_happen_and_spawns_nothing() {
        let setup = Setup::new("printf '1\\n2\\n3\\n'", 2);
        let herdr = herdr();
        let mut ledger = ledger(&[member("zpr-1", Some("prs"), false)]);

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "skipped: exists zpr-1",
                "would add zpr-2 (template pr)",
                "skipped: no slot zpr-3",
                "prs: 0 would retire, 1 would add, 2 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
        assert!(herdr.tabs().is_empty());
        assert!(herdr.started().is_empty());
        assert_eq!(ledger.0.keys().collect::<Vec<_>>(), ["zpr-1"]);
    }

    #[test]
    fn only_a_dry_run_prints_a_succeeding_sources_stderr() {
        let setup = Setup::new("echo 1; echo 'skipped 2: blocked' >&2", 2);

        let dry = setup
            .feed(&herdr(), &mut MemLedger::default(), true)
            .unwrap();
        let real = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();

        assert_eq!(
            dry.lines,
            [
                "source: skipped 2: blocked",
                "would add zpr-1 (template pr)",
                "prs: 0 would retire, 1 would add, 0 skipped, 0 errors",
            ]
        );
        assert!(!real.lines.iter().any(|l| l.starts_with("source:")));
    }

    #[test]
    fn dry_run_makes_no_herdr_call() {
        let setup = Setup::with_done("printf '1\\n2\\n'", 1, "test -f done-{number}");
        setup.touch("done-1");
        let mut herdr = herdr();
        herdr.unreachable = true;
        let mut zpr = member("zpr-1", Some("prs"), false);
        zpr.params = Some([("number".to_string(), "1".to_string())].into());
        let mut ledger = ledger(&[zpr]);

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would retire zpr-1",
                "skipped: exists zpr-1",
                "would add zpr-2 (template pr)",
                "prs: 1 would retire, 1 would add, 1 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
    }

    #[test]
    fn a_member_whose_done_check_exits_0_is_retired_and_closed_and_its_slot_refilled() {
        let setup = Setup::with_done("cat tasks", 1, "test -f done-{number}");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        setup.tasks("1\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        let tab = herdr.tabs()[0].id.clone();
        setup.tasks("2\n");
        setup.touch("done-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                format!("retired zpr-1; closed tab {tab}"),
                "added zpr-2".into(),
                "prs: 1 retired, 1 added, 0 skipped, 0 errors".into(),
            ]
        );
        assert_eq!(fed.code, 0);
        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(
            herdr.tabs().iter().map(|t| &t.label).collect::<Vec<_>>(),
            ["zpr-2"]
        );
    }

    #[test]
    fn retiring_a_done_member_removes_its_notify_marks_only() {
        let setup = Setup::with_done("cat tasks", 1, "test -f done-{number}");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        setup.tasks("1\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        let mailboxes = setup.config.path().join("reports");
        fs::create_dir_all(&mailboxes).unwrap();
        for member in ["zpr-1", "zpr-9"] {
            fs::write(
                mailboxes.join(format!("{member}.notified")),
                "question t1\n",
            )
            .unwrap();
            fs::write(mailboxes.join(format!("{member}.blocked")), "").unwrap();
        }
        setup.touch("done-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        assert!(!mailboxes.join("zpr-1.notified").exists());
        assert!(!mailboxes.join("zpr-1.blocked").exists());
        assert!(mailboxes.join("zpr-9.notified").exists());
        assert!(mailboxes.join("zpr-9.blocked").exists());
        assert_eq!(fed.code, 0);
    }

    #[test]
    fn retiring_a_done_member_without_notify_marks_is_not_an_error() {
        let setup = Setup::with_done("cat tasks", 1, "test -f done-{number}");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        setup.tasks("1\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        let tab = herdr.tabs()[0].id.clone();
        setup.touch("done-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], format!("retired zpr-1; closed tab {tab}"));
        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(fed.code, 0);
    }

    /// A ledger holding `zpr-1`, a member of `prs` spawned by an earlier feed.
    fn fed_one(setup: &Setup, herdr: &FakeHerdr) -> MemLedger {
        let mut ledger = MemLedger::default();
        setup.tasks("1\n");
        setup.feed(herdr, &mut ledger, false).unwrap();
        setup.tasks("");
        ledger
    }

    #[test]
    fn a_done_check_exiting_1_leaves_the_member_open_and_other_exits_warn() {
        for (done, line) in [
            ("exit 1", "still open zpr-1"),
            ("exit 2", "warning: check failed zpr-1: exit 2"),
            (
                "echo nope >&2; exit 127",
                "warning: check failed zpr-1: exit 127: nope",
            ),
            (
                "kill -9 $$",
                "warning: check failed zpr-1: signal: 9 (SIGKILL)",
            ),
        ] {
            let setup = Setup::with_done("cat tasks", 1, done);
            let herdr = herdr();
            let mut ledger = fed_one(&setup, &herdr);
            let before = ledger.0.clone();

            let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

            assert_eq!(
                fed.lines,
                [line, "prs: 0 retired, 0 added, 0 skipped, 0 errors"],
                "{done}"
            );
            assert_eq!(fed.code, 0, "{done}");
            assert_eq!(ledger.0, before, "{done}");
            assert_eq!(herdr.tabs().len(), 1, "{done}");
        }
    }

    #[test]
    fn a_hung_done_check_is_killed_at_the_timeout_and_warns() {
        let setup = Setup::with_done("cat tasks", 1, "sleep 30");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        let before = ledger.0.clone();
        let started = std::time::Instant::now();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            fed.lines[0],
            "warning: check failed zpr-1: timed out after 1s"
        );
        assert_eq!(ledger.0, before);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_done_check_that_leaves_a_child_running_does_not_hang_feed() {
        let setup = Setup::with_done("cat tasks", 1, "sleep 30 & exit 1");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        let started = std::time::Instant::now();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(fed.lines[0], "still open zpr-1");
    }

    #[test]
    fn members_without_params_or_a_done_check_are_skipped() {
        let setup = Setup::with_template(
            "cat tasks",
            5,
            "done = \"exit 0\"\n[template.chore]\nparams = []\nprompt = \"tidy\"\n",
        );
        setup.tasks("");
        let herdr = herdr();
        let mut chore = member("chore", Some("prs"), false);
        chore.template = Some("chore".into());
        chore.params = Some(Default::default());
        let mut gone = member("gone-template", Some("prs"), false);
        gone.template = Some("removed".into());
        let mut ledger = ledger(&[member("zpr-9", Some("prs"), false), chore, gone]);
        let before = ledger.0.clone();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "warning: zpr-9 has no recorded params; skipping its checks",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(ledger.0, before);
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn members_of_other_herds_and_retired_members_are_never_checked_or_retired() {
        let setup = Setup::with_done("cat tasks", 5, "touch ran-{name}; exit 0");
        setup.tasks("");
        let herdr = herdr();
        let params = Some([("number".to_string(), "1".to_string())].into());
        let mut other = member("other", Some("issues"), false);
        other.params = params.clone();
        let mut retired = member("zpr-1", Some("prs"), true);
        retired.params = params;
        let mut ledger = ledger(&[other, retired]);
        let before = ledger.0.clone();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines, ["prs: 0 retired, 0 added, 0 skipped, 0 errors"]);
        assert_eq!(ledger.0, before);
        assert_eq!(herdr.mutations(), 0);
        let ran: Vec<_> = fs::read_dir(setup.repo.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().starts_with("ran-"))
            .collect();
        assert!(ran.is_empty(), "{ran:?}");
    }

    #[test]
    fn a_done_check_that_cannot_render_for_a_member_warns_and_leaves_it_alone() {
        let setup = Setup::with_done("cat tasks", 5, "exit 0");
        fs::write(
            setup.config.path().join("herds/prs.toml"),
            format!(
                "repo = {:?}\n[template.pr]\nparams = [\"number\", \"repo\"]\n\
                 prompt = \"go\"\ndone = \"gh pr view {{number}} -R {{repo}}\"\n\
                 [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 5\n",
                setup.repo.path().display().to_string()
            ),
        )
        .unwrap();
        let herdr = herdr();
        let mut zpr = member("zpr-1", Some("prs"), false);
        zpr.params = Some([("number".to_string(), "1".to_string())].into());
        let mut ledger = ledger(&[zpr]);
        let before = ledger.0.clone();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "warning: check failed zpr-1: unknown placeholder {repo}",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(ledger.0, before);
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn the_done_check_renders_params_built_ins_and_an_unrecorded_branch_from_the_template() {
        let setup = Setup::with_template(
            "cat tasks",
            5,
            "branch = \"review/{number}-{name}\"\n\
             done = \"printf '%s|' {number} {name} {herd} {branch} {worktree} {pane} > seen; exit 1\"\n",
        );
        setup.tasks("");
        let mut zpr = member("zpr-4", Some("prs"), false);
        zpr.params = Some([("number".to_string(), "4".to_string())].into());
        zpr.worktree = Some("/src/wt/zpr-4".into());
        let mut ledger = ledger(&[zpr]);

        let fed = setup.feed(&herdr(), &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "still open zpr-4");
        assert_eq!(
            fs::read_to_string(setup.repo.path().join("seen")).unwrap(),
            "4|zpr-4|prs|review/4-zpr-4|/src/wt/zpr-4|w1:p9|"
        );
    }

    #[test]
    fn the_done_check_sees_the_branch_and_worktree_recorded_at_spawn() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let config = tempfile::tempdir().unwrap();
        fs::create_dir(config.path().join("herds")).unwrap();
        let write_herd = |branch: &str| {
            let herd = format!(
                "repo = {:?}\n[template.pr]\nparams = [\"number\"]\nname = \"zpr-{{number}}\"\n\
                 branch = {branch:?}\nprompt = \"review {{number}}\"\n\
                 done = \"printf '%s|' {{branch}} {{worktree}} > seen; exit 1\"\n\
                 [queue]\ntemplate = \"pr\"\nsource = \"cat tasks\"\nmax = 1\n",
                repo.display().to_string(),
            );
            fs::write(config.path().join("herds/prs.toml"), herd).unwrap();
        };
        let paths = Paths::under(config.path());
        let req = FeedRequest {
            shepherd: &crate::authority::MemShepherd::default(),
            herd: "prs".into(),
            dry_run: false,
            ready_timeout: Duration::from_secs(60),
            command_timeout: Duration::from_secs(1),
            own_pane: None,
            own_lineage: vec![],
            own_socket: None,
            mailboxes: &FileMailboxes::at(&config.path().join("reports")),
            claude_dir: None,
            after_merge_timeout: Duration::from_secs(5),
            after_merge_wait: Duration::from_secs(5),
            owner: OWNER,
            procs: &*LIVE,
            paused: Box::leak(Box::new(crate::authority::MemPaused::default())),
            locks: &crate::authority::MemLocks::default(),
            lead: None,
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            lfs: &crate::lfs_lock::GitLfs,
            requester: None,
            elsewhere: None,
            reserve: None,
        };
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        write_herd("old/{number}");
        fs::write(repo.join("tasks"), "7\n").unwrap();
        feed(&herdr, &mut ledger, &paths, &req, Some("w1")).unwrap();

        write_herd("new/{number}");
        let fed = feed(&herdr, &mut ledger, &paths, &req, Some("w1")).unwrap();

        assert_eq!(fed.lines[0], "still open zpr-7");
        let wt = root.path().join("proj/worktrees/old-7");
        assert_eq!(
            fs::read_to_string(repo.join("seen")).unwrap(),
            format!("old/7|{}|", wt.display())
        );
    }

    #[test]
    fn a_member_with_a_recorded_empty_branch_gets_an_empty_branch() {
        let setup = Setup::with_template(
            "cat tasks",
            5,
            "branch = \"review/{number}\"\ndone = \"printf '[%s]' {branch} > seen; exit 1\"\n",
        );
        setup.tasks("");
        let mut zpr = member("zpr-4", Some("prs"), false);
        zpr.params = Some([("number".to_string(), "4".to_string())].into());
        zpr.branch = Some(String::new());
        let mut ledger = ledger(&[zpr]);

        setup.feed(&herdr(), &mut ledger, false).unwrap();

        assert_eq!(
            fs::read_to_string(setup.repo.path().join("seen")).unwrap(),
            "[]"
        );
    }

    #[test]
    fn values_rendered_into_the_done_check_are_shell_quoted() {
        let setup = Setup::with_done("cat tasks", 5, "printf '%s\\n' {number} > seen; exit 1");
        setup.tasks("");
        for (i, value) in ["1;touch pwned", "$(touch pwned)", "`touch pwned`", "it's"]
            .into_iter()
            .enumerate()
        {
            let mut zpr = member(&format!("zpr-{i}"), Some("prs"), false);
            zpr.params = Some([("number".to_string(), value.to_string())].into());
            let mut ledger = ledger(&[zpr]);

            let fed = setup.feed(&herdr(), &mut ledger, false).unwrap();

            assert_eq!(fed.lines[0], format!("still open zpr-{i}"), "{value}");
            assert_eq!(
                fs::read_to_string(setup.repo.path().join("seen")).unwrap(),
                format!("{value}\n")
            );
            assert!(!setup.repo.path().join("pwned").exists(), "{value}");
        }
    }

    #[test]
    fn a_member_whose_tab_is_gone_is_still_checked_and_retired() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        setup.tasks("");
        let mut zpr = member("zpr-1", Some("prs"), false);
        zpr.params = Some([("number".to_string(), "1".to_string())].into());
        let mut ledger = ledger(&[zpr]);

        let fed = setup.feed(&herdr(), &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "retired zpr-1; tab already gone");
        assert!(ledger.0["zpr-1"].retired);
    }

    #[test]
    fn a_done_member_retires_with_its_tokens_recorded_in_its_mailbox() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        setup.tasks("");
        let mut zpr = member("zpr-1", Some("prs"), false);
        zpr.params = Some([("number".to_string(), "1".to_string())].into());
        zpr.session_id = Some("s1".into());
        let mut ledger = ledger(&[zpr]);
        let claude = tempfile::tempdir().unwrap();
        let project = claude.path().join("projects/-repo");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("s1.jsonl"),
            r#"{"type":"assistant","timestamp":"2026-11-01T00:10:00Z","message":{"id":"m1","model":"opus","usage":{"input_tokens":1,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":4}}}"#,
        )
        .unwrap();
        let mut req = setup.request(false, None);
        req.claude_dir = Some(claude.path().to_path_buf());

        let fed = feed(&herdr(), &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert!(ledger.0["zpr-1"].retired, "{:?}", fed.lines);
        let mailbox =
            fs::read_to_string(setup.config.path().join("reports/zpr-1/mailbox.jsonl")).unwrap();
        let entry: serde_json::Value = serde_json::from_str(mailbox.trim_end()).unwrap();
        assert_eq!(entry["kind"], "usage");
        assert_eq!(
            entry["models"]["opus"],
            serde_json::json!({"input": 1, "cache_write": 2, "cache_read": 3, "output": 4})
        );
    }

    #[test]
    fn reaping_keeps_retires_safety_rules_such_as_sparing_the_tab_running_feed() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        let tab = herdr.tabs()[0].id.clone();
        let req = FeedRequest {
            shepherd: &crate::authority::MemShepherd::default(),
            herd: "prs".into(),
            dry_run: false,
            ready_timeout: Duration::from_secs(60),
            command_timeout: Duration::from_secs(1),
            own_pane: Some(ledger.0["zpr-1"].pane_id.clone()),
            own_socket: None,
            mailboxes: &FileMailboxes::at(&PathBuf::from("/nonexistent/reports")),
            claude_dir: None,
            after_merge_timeout: Duration::from_secs(5),
            after_merge_wait: Duration::from_secs(5),
            owner: OWNER,
            procs: &*LIVE,
            paused: Box::leak(Box::new(crate::authority::MemPaused::default())),
            locks: &crate::authority::MemLocks::default(),
            lead: None,
            own_lineage: vec![],
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            lfs: &crate::lfs_lock::GitLfs,
            requester: None,
            elsewhere: None,
            reserve: None,
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(
            fed.lines[0],
            format!("retired zpr-1; kept tab {tab}: it is running this command")
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    /// A ledger that reads but refuses every write.
    struct ReadOnly(MemLedger);

    impl Ledger for ReadOnly {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
            self.0.entries()
        }

        fn record(&mut self, _: AgentRecord) -> Result<()> {
            anyhow::bail!("read-only")
        }

        fn update(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            anyhow::bail!("read-only")
        }

        fn remove_herd(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&[String]) -> anyhow::Result<()>,
        ) -> anyhow::Result<crate::ledger::RemovedHerd> {
            unreachable!()
        }
        fn started(
            &mut self,
            _: &dyn crate::report::Mailboxes,
            _: &str,
            _: std::time::SystemTime,
            _resumed: bool,
        ) -> Result<Option<String>> {
            anyhow::bail!("read-only")
        }
    }

    #[test]
    fn a_retire_that_fails_before_marking_counts_only_as_an_error() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        let herdr = herdr();
        let mut ledger = ReadOnly(fed_one(&setup, &herdr));
        let req = FeedRequest {
            shepherd: &crate::authority::MemShepherd::default(),
            herd: "prs".into(),
            dry_run: false,
            ready_timeout: Duration::from_secs(60),
            command_timeout: Duration::from_secs(1),
            own_pane: None,
            own_lineage: vec![],
            own_socket: None,
            mailboxes: &FileMailboxes::at(&PathBuf::from("/nonexistent/reports")),
            claude_dir: None,
            after_merge_timeout: Duration::from_secs(5),
            after_merge_wait: Duration::from_secs(5),
            owner: OWNER,
            procs: &*LIVE,
            paused: Box::leak(Box::new(crate::authority::MemPaused::default())),
            locks: &crate::authority::MemLocks::default(),
            lead: None,
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            lfs: &crate::lfs_lock::GitLfs,
            requester: None,
            elsewhere: None,
            reserve: None,
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(
            fed.lines,
            [
                "error: retire zpr-1: error: read-only",
                "prs: 0 retired, 0 added, 0 skipped, 1 error",
            ]
        );
        assert_eq!(fed.code, 1);
        assert!(!ledger.0.0["zpr-1"].retired);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_retire_that_fails_after_marking_counts_as_retired_and_as_an_error() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        let mut herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        herdr.fail_close_tab = true;
        setup.tasks("2\n");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(
            fed.lines[0].starts_with("error: retire zpr-1: retired zpr-1; error: "),
            "{:?}",
            fed.lines
        );
        assert_eq!(fed.lines[1], "added zpr-2");
        assert_eq!(fed.lines[2], "prs: 1 retired, 1 added, 0 skipped, 1 error");
        assert_eq!(fed.code, 1);
    }

    #[test]
    fn dry_run_runs_done_checks_retires_nothing_and_counts_the_freed_slot() {
        let setup = Setup::with_done("cat tasks", 1, "touch checked; exit 0");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.tasks("2\n");
        let before = ledger.0.clone();
        let mutations = herdr.mutations();

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would retire zpr-1",
                "would add zpr-2 (template pr)",
                "prs: 1 would retire, 1 would add, 0 skipped, 0 errors",
            ]
        );
        assert!(setup.repo.path().join("checked").exists());
        assert_eq!(ledger.0, before);
        assert_eq!(herdr.mutations(), mutations);
    }

    fn pause_herd(setup: &Setup) {
        let at = humantime::parse_rfc3339("2026-11-05T09:00:00Z").unwrap();
        let herds = crate::pause::Herds::One("prs");
        crate::pause::pause(
            &setup.paths(),
            &crate::pause::FilePaused::new(&setup.paths().paused),
            herds,
            Some("freeze"),
            at,
        )
        .unwrap();
    }

    #[test]
    fn a_paused_herd_retires_finished_members_and_spawns_nothing() {
        let setup = Setup::with_done("cat tasks; touch source-ran", 2, "test -f done-{number}");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        let tab = herdr.tabs()[0].id.clone();
        fs::remove_file(setup.repo.path().join("source-ran")).unwrap();
        setup.tasks("2\n3\n");
        setup.touch("done-1");
        pause_herd(&setup);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                format!("retired zpr-1; closed tab {tab}"),
                "prs paused since 2026-11-05T09:00:00Z: spawned nothing".into(),
            ]
        );
        assert_eq!(fed.code, 0);
        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0.len(), 1);
        assert!(herdr.tabs().is_empty());
        assert!(!setup.repo.path().join("source-ran").exists());
    }

    #[test]
    fn a_paused_herds_dry_run_reports_what_it_would_retire_and_spawns_nothing() {
        let setup = Setup::with_done("cat tasks", 2, "test -f done-{number}");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.tasks("2\n");
        setup.touch("done-1");
        pause_herd(&setup);
        let mutations = herdr.mutations();

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would retire zpr-1",
                "prs paused since 2026-11-05T09:00:00Z: spawned nothing",
            ]
        );
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(herdr.mutations(), mutations);
    }

    #[test]
    fn a_paused_herd_whose_retire_fails_exits_1() {
        let setup = Setup::with_done("cat tasks", 1, "exit 0");
        let herdr = herdr();
        let mut ledger = ReadOnly(fed_one(&setup, &herdr));
        pause_herd(&setup);
        let req = FeedRequest {
            shepherd: &crate::authority::MemShepherd::default(),
            herd: "prs".into(),
            dry_run: false,
            ready_timeout: Duration::from_secs(60),
            command_timeout: Duration::from_secs(1),
            own_pane: None,
            own_lineage: vec![],
            own_socket: None,
            mailboxes: &FileMailboxes::at(&PathBuf::from("/nonexistent/reports")),
            claude_dir: None,
            after_merge_timeout: Duration::from_secs(5),
            after_merge_wait: Duration::from_secs(5),
            owner: OWNER,
            procs: &*LIVE,
            paused: &crate::pause::FilePaused::new(&setup.paths().paused),
            locks: &crate::authority::MemLocks::default(),
            lead: None,
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            lfs: &crate::lfs_lock::GitLfs,
            requester: None,
            elsewhere: None,
            reserve: None,
        };

        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(
            fed.lines,
            [
                "error: retire zpr-1: error: read-only",
                "prs paused since 2026-11-05T09:00:00Z: spawned nothing",
            ]
        );
        assert_eq!(fed.code, 1);
    }

    #[test]
    fn an_unreadable_pause_retires_warns_and_spawns_nothing() {
        for dry_run in [false, true] {
            let setup = Setup::with_done("cat tasks; touch source-ran", 2, "test -f done-{number}");
            let herdr = herdr();
            let mut ledger = fed_one(&setup, &herdr);
            fs::remove_file(setup.repo.path().join("source-ran")).unwrap();
            setup.tasks("2\n");
            setup.touch("done-1");
            let paused = setup.paths().paused;
            fs::create_dir_all(&paused).unwrap();
            fs::write(paused.join("prs"), "").unwrap();

            let fed = setup.feed(&herdr, &mut ledger, dry_run).unwrap();

            assert_eq!(fed.lines.len(), 3, "{:?}", fed.lines);
            let warning = "warning: prs's pause is unreadable, counted as paused: parse ";
            assert!(fed.lines[0].starts_with(warning), "{:?}", fed.lines);
            let retired = if dry_run {
                "would retire zpr-1"
            } else {
                "retired zpr-1"
            };
            assert!(fed.lines[1].starts_with(retired), "{:?}", fed.lines);
            assert_eq!(fed.lines[2], "prs paused (time unknown): spawned nothing");
            assert_eq!(fed.code, 0);
            assert_eq!(ledger.0["zpr-1"].retired, !dry_run);
            assert_eq!(ledger.0.len(), 1);
            assert!(!setup.repo.path().join("source-ran").exists());
        }
    }

    #[test]
    fn a_resumed_herd_spawns_again() {
        let setup = Setup::new("cat tasks", 1);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        setup.tasks("1\n");
        pause_herd(&setup);
        let herds = crate::pause::Herds::One("prs");
        let reports = setup.config.path().join("reports");
        crate::pause::resume(
            &setup.paths(),
            &crate::pause::FilePaused::new(&setup.paths().paused),
            &ledger,
            &crate::report::FileMailboxes::at(&reports),
            &crate::watch::WatchLocks::in_dir(&reports),
            &crate::handoff::FileHandoffs::new(&setup.paths().state),
            herds,
        )
        .unwrap();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "added zpr-1");
    }

    #[test]
    fn a_hung_source_is_killed_at_the_timeout_and_changes_nothing() {
        let setup = Setup::new("sleep 30", 5);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let started = std::time::Instant::now();

        let err = setup.feed(&herdr, &mut ledger, false).unwrap_err();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            format!("{err:#}"),
            "source: \"sleep 30\" timed out after 1s"
        );
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_source_that_leaves_a_child_running_does_not_hang_feed() {
        let setup = Setup::new("echo 1; sleep 30 &", 5);
        let started = std::time::Instant::now();

        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(fed.lines[0], "added zpr-1");
    }

    #[test]
    fn a_member_hosted_elsewhere_holds_no_slot_here_and_is_never_checked_or_retired() {
        let setup = Setup::with_done("printf '2\\n'", 1, "touch checked; true");
        let herdr = herdr();
        let mut ledger = ledger(&[on_laptop("zpr-1")]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "left zpr-1: it runs on laptop, which this feed doesn't reach",
                "added zpr-2",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ]
        );
        assert!(!ledger.0["zpr-1"].retired);
        assert!(!setup.repo.path().join("checked").exists());
    }

    #[test]
    fn a_joined_machines_feed_leaves_another_hosts_members_unsaid_and_skips_their_names() {
        let setup = Setup::with_done("printf '1\\n2\\n'", 1, "touch checked; true");
        let herdr = herdr();
        let mut desk = on_laptop("zpr-1");
        desk.host = Some("desk".into());
        let others = [(desk.name.clone(), desk)].into();
        let path = setup.config.path().join("joined/ledger.json");
        let mut ledger = crate::ledger::FileLedger::beside(path, "laptop".into(), others);

        let req = setup.request(false, None);
        let fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(
            fed.lines,
            [
                "skipped: exists zpr-1",
                "added zpr-2",
                "prs: 0 retired, 1 added, 1 skipped, 0 errors"
            ]
        );
        assert!(!setup.repo.path().join("checked").exists());
    }

    fn on_laptop(name: &str) -> AgentRecord {
        let mut away = member(name, Some("prs"), false);
        away.host = Some("laptop".into());
        away.params = Some([("number".to_string(), "1".to_string())].into());
        away
    }

    /// An authority whose reservations are `held`, each name by its host;
    /// unreachable when `down`.
    struct Reservations {
        held: Vec<(&'static str, &'static str)>,
        down: bool,
        checked_by: CheckedBy,
        asked: std::cell::RefCell<Vec<String>>,
    }

    impl Reservations {
        fn holding(held: &[(&'static str, &'static str)]) -> Reservations {
            Reservations {
                held: held.to_vec(),
                down: false,
                checked_by: CheckedBy::Authority,
                asked: Default::default(),
            }
        }

        fn down() -> Reservations {
            Reservations {
                down: true,
                ..Reservations::holding(&[])
            }
        }

        /// Each `<member> <card>` asked for, in order.
        fn asked(&self) -> Vec<String> {
            self.asked.borrow().clone()
        }
    }

    impl Reserve for Reservations {
        fn reserve(&self, herd: &str, member: &str, card: &str) -> Result<(Reserved, CheckedBy)> {
            assert_eq!(herd, "prs");
            self.asked.borrow_mut().push(format!("{member} {card}"));
            if self.down {
                bail!("the authority is down");
            }
            let reserved = match self.held.iter().find(|(name, _)| *name == member) {
                Some((_, host)) => Reserved::HeldBy(host.to_string()),
                None => Reserved::Granted,
            };
            Ok((reserved, self.checked_by.clone()))
        }

        fn reserve_unasked(
            &self,
            herd: &str,
            member: &str,
            card: &str,
            why: &str,
        ) -> Result<(Reserved, CheckedBy)> {
            assert_eq!(CheckedBy::Here(why.into()), self.checked_by);
            self.reserve(herd, member, &format!("{card} unasked"))
        }
    }

    impl Setup {
        fn feed_reserving(
            &self,
            herdr: &FakeHerdr,
            ledger: &mut MemLedger,
            dry_run: bool,
            authority: &Reservations,
        ) -> Fed {
            let req = FeedRequest {
                reserve: Some(authority),
                ..self.request(dry_run, None)
            };
            feed(herdr, ledger, &self.paths(), &req, Some("w1")).unwrap()
        }
    }

    #[test]
    fn a_feed_asks_an_authority_whose_host_cant_answer_for_its_first_name_alone() {
        let setup = Setup::new("printf '1\\n2\\n3\\n'", 3);
        let authority = Reservations {
            checked_by: CheckedBy::Here("the host hasn't answered".into()),
            ..Reservations::holding(&[("zpr-1", "laptop")])
        };

        let fed = setup.feed_reserving(&herdr(), &mut ledger(&[]), false, &authority);

        assert_eq!(fed.code, 0, "{:?}", fed.lines);
        let asked = ["zpr-1 1", "zpr-2 2 unasked", "zpr-3 3 unasked"];
        assert_eq!(authority.asked(), asked);
    }

    #[test]
    fn a_name_another_host_reserved_is_skipped_and_its_slot_fed_the_next_task() {
        let setup = Setup::new("printf '1\\n2\\n'", 1);
        let herdr = herdr();
        let mut ledger = ledger(&[]);
        let authority = Reservations::holding(&[("zpr-1", "laptop")]);

        let fed = setup.feed_reserving(&herdr, &mut ledger, false, &authority);

        assert_eq!(
            fed.lines,
            [
                "skipped zpr-1: reserved by laptop",
                "added zpr-2",
                "prs: 0 retired, 1 added, 1 skipped, 0 errors",
            ]
        );
        assert_eq!(authority.asked(), ["zpr-1 1", "zpr-2 2"]);
        assert_eq!(herdr.prompts(), [("zpr-2".into(), "review 2".into())]);
    }

    #[test]
    fn a_reserve_that_fails_stops_the_feed_before_it_spawns() {
        let setup = Setup::new("printf '1\\n2\\n'", 2);
        let herdr = herdr();
        let mut ledger = ledger(&[]);

        let fed = setup.feed_reserving(&herdr, &mut ledger, false, &Reservations::down());

        assert_eq!(
            fed.lines,
            [
                "error: 1: reserve zpr-1: the authority is down; stopping",
                "prs: 0 retired, 0 added, 0 skipped, 1 error",
            ]
        );
        assert_eq!(fed.code, 1);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn names_checked_in_this_machines_own_log_are_fed_and_said_so_once() {
        let setup = Setup::new("printf '1\\n2\\n3\\n'", 2);
        let herdr = herdr();
        let mut ledger = ledger(&[]);
        let own_log = Reservations {
            checked_by: CheckedBy::OwnLog,
            ..Reservations::holding(&[("zpr-1", "laptop")])
        };

        let fed = setup.feed_reserving(&herdr, &mut ledger, false, &own_log);

        assert_eq!(
            fed.lines,
            [
                "warning: the authority is down, so names were checked in this machine's own \
                 log; start `loopherd authority serve`",
                "skipped zpr-1: reserved by laptop",
                "added zpr-2",
                "added zpr-3",
                "prs: 0 retired, 2 added, 1 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
    }

    #[test]
    fn a_dry_run_reserves_nothing() {
        let setup = Setup::new("printf '1\\n'", 1);
        let herdr = herdr();
        let mut ledger = ledger(&[]);
        let authority = Reservations::holding(&[("zpr-1", "laptop")]);

        let fed = setup.feed_reserving(&herdr, &mut ledger, true, &authority);

        assert_eq!(fed.lines[0], "would add zpr-1 (template pr)");
        assert!(authority.asked().is_empty());
    }

    /// The hosts a feed reaches, answering each request with `answer`, or
    /// failing to send it with that error.
    struct Hosts {
        answer: Result<crate::host_loop::requests::Done, String>,
        /// Whether a send that fails does so by waiting out its host's answer.
        silent: bool,
        sent: std::cell::RefCell<Vec<(String, String, Request, Duration)>>,
        /// The herd's fold of `hosts` and `waiting`, which recorded waits change.
        fold: std::cell::RefCell<serde_json::Value>,
    }

    impl Hosts {
        fn answering(code: i32, message: &str) -> Hosts {
            Hosts::answering_with(crate::host_loop::requests::Done {
                code,
                message: message.into(),
                unreached: false,
            })
        }

        fn answering_with(done: crate::host_loop::requests::Done) -> Hosts {
            Hosts {
                answer: Ok(done),
                silent: false,
                sent: Default::default(),
                fold: Default::default(),
            }
        }

        fn unreached(why: &str) -> Hosts {
            Hosts {
                answer: Err(why.into()),
                silent: false,
                sent: Default::default(),
                fold: Default::default(),
            }
        }

        /// Each request sent, with the herd and host it went to.
        fn requests(&self) -> Vec<(String, String, Request)> {
            let sent = self.sent.borrow();
            sent.iter()
                .map(|(herd, host, request, wait)| {
                    assert_eq!(*wait, ELSEWHERE_WAIT);
                    (herd.clone(), host.clone(), request.clone())
                })
                .collect()
        }
    }

    impl Elsewhere for Hosts {
        fn label(&self) -> &str {
            "desk"
        }

        fn serves(&self) -> bool {
            true
        }

        fn send(
            &self,
            herd: &str,
            host: &str,
            request: &Request,
            wait: Duration,
        ) -> Result<crate::host_loop::requests::Done> {
            let sent = (herd.into(), host.into(), request.clone(), wait);
            self.sent.borrow_mut().push(sent);
            self.answer.clone().map_err(|e| match self.silent {
                true => Unanswered(e).into(),
                false => anyhow!(e),
            })
        }

        fn away(&self, herd: &str) -> Result<Away> {
            assert_eq!(herd, "prs");
            Ok(Away::of(&self.fold.borrow()))
        }

        fn set_waiting(&self, herd: &str, member: &str, wait: Option<&Wait>) -> Result<()> {
            let event = crate::herd_log::Event {
                seq: 0,
                write_id: String::new(),
                body: crate::away::wait_body(member, wait),
            };
            assert_eq!(herd, "prs");
            crate::herd_state::fold(&mut self.fold.borrow_mut(), &event);
            Ok(())
        }
    }

    impl Hosts {
        fn laptop(self, connected: bool) -> Hosts {
            let event = crate::herd_log::Event {
                seq: 0,
                write_id: String::new(),
                body: serde_json::json!({
                    "kind": "host.state", "host": "laptop", "connected": connected,
                    "since": "2026-12-19T10:00:00Z",
                }),
            };
            crate::herd_state::fold(&mut self.fold.borrow_mut(), &event);
            self
        }

        fn waiting(&self) -> serde_json::Value {
            self.fold.borrow()["waiting"].clone()
        }
    }

    impl Setup {
        /// Like `feed`, reaching other hosts through `hosts`.
        fn feed_reaching(&self, herdr: &FakeHerdr, ledger: &mut MemLedger, hosts: &Hosts) -> Fed {
            let req = FeedRequest {
                elsewhere: Some(hosts),
                reserve: None,
                ..self.request(false, None)
            };
            feed_through(herdr, ledger, &self.paths(), &req).unwrap()
        }
    }

    fn sent(request: Request) -> (String, String, Request) {
        ("prs".into(), "laptop".into(), request)
    }

    #[test]
    fn a_feed_reaching_its_host_runs_a_remote_members_after_merge_here_then_has_its_host_note_and_reap_it()
     {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = ledger(&[on_laptop("zpr-1")]);
        setup.tasks("");
        setup.touch("merged-1");
        setup.touch("done-1");
        let hosts = Hosts::answering(0, "retired zpr-1; tab closed");

        let first = setup.feed_reaching(&herdr, &mut ledger, &hosts);
        let second = setup.feed_reaching(&herdr, &mut ledger, &hosts);

        assert_eq!(
            first.lines,
            [
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
                "after_merge zpr-1: ok",
            ]
        );
        assert_eq!(setup.read("log").unwrap(), "ran\n");
        assert_eq!(
            second.lines,
            [
                "retired zpr-1; tab closed",
                "prs: 1 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(
            hosts.requests(),
            [
                sent(Request::Note {
                    member: "zpr-1".into(),
                    created: Some(on_laptop("zpr-1").created),
                    text: "after_merge ok".into(),
                }),
                sent(Request::Reap {
                    member: "zpr-1".into(),
                    created: Some(on_laptop("zpr-1").created),
                    outcome: Outcome::Merged,
                    spawned: false,
                }),
            ]
        );
        assert!(setup.notes("zpr-1").is_empty());
        // Retired here only once its host's member_set arrives.
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn a_feed_reaching_its_host_leaves_a_remote_member_to_its_own_hosts_lead() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut lead = on_laptop("lead-prs-laptop");
        lead.role = Some(crate::ledger::Role::Lead);
        let mut ledger = ledger(&[lead, on_laptop("zpr-1")]);
        setup.tasks("");
        setup.touch("merged-1");
        setup.touch("done-1");
        let hosts = Hosts::answering(0, "retired zpr-1; tab closed");

        let fed = setup.feed_reaching(&herdr, &mut ledger, &hosts);

        assert_eq!(
            fed.lines,
            [
                "left zpr-1: lead-prs-laptop reaps it on laptop",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert!(setup.read("log").is_none());
        assert!(hosts.requests().is_empty());
        assert_eq!(ledger.0["zpr-1"].after_merge, None);
    }

    #[test]
    fn a_remote_members_after_merge_waits_while_its_host_is_disconnected_and_runs_once_back() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = ledger(&[on_laptop("zpr-1")]);
        setup.tasks("");
        setup.touch("merged-1");
        let hosts = Hosts::answering(0, "noted").laptop(false);

        let away = setup.feed_reaching(&herdr, &mut ledger, &hosts);
        let wait_while_away = hosts.waiting();
        let hosts = hosts.laptop(true);
        let back = setup.feed_reaching(&herdr, &mut ledger, &hosts);
        let again = setup.feed_reaching(&herdr, &mut ledger, &hosts);

        assert_eq!(
            away.lines,
            [
                "waiting: after_merge for zpr-1, laptop disconnected since 2026-12-19T10:00:00Z",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(away.code, 0);
        assert_eq!(
            wait_while_away,
            serde_json::json!({"zpr-1": {"step": "after_merge", "host": "laptop"}})
        );
        assert_eq!(back.lines.last().unwrap(), "after_merge zpr-1: ok");
        assert_eq!(
            again.lines,
            [
                "still open zpr-1",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors"
            ]
        );
        assert_eq!(setup.read("log").unwrap(), "ran\n");
        let note = Request::Note {
            member: "zpr-1".into(),
            created: Some(on_laptop("zpr-1").created),
            text: "after_merge ok".into(),
        };
        assert_eq!(hosts.requests(), [sent(note)]);
        assert_eq!(hosts.waiting(), serde_json::json!({}));
    }

    #[test]
    fn a_remote_members_retire_waits_while_its_host_is_disconnected_holding_no_slot_here() {
        let setup = Setup::with_done("printf '2\\n'", 1, "test -f done-{number}");
        setup.touch("done-1");
        let herdr = herdr();
        let mut ledger = ledger(&[on_laptop("zpr-1")]);
        let hosts = Hosts::answering(0, "retired zpr-1; tab closed").laptop(false);

        let fed = setup.feed_reaching(&herdr, &mut ledger, &hosts);

        assert_eq!(
            fed.lines,
            [
                "waiting: retire for zpr-1, laptop disconnected since 2026-12-19T10:00:00Z",
                "added zpr-2",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(hosts.requests(), []);
        assert_eq!(
            hosts.waiting(),
            serde_json::json!({"zpr-1": {"step": "retire", "host": "laptop"}})
        );
        assert!(!ledger.0["zpr-1"].retired);
    }

    #[test]
    fn a_remote_members_reap_unsent_is_a_warning_and_one_its_host_refuses_is_an_error() {
        for (hosts, line, code) in [
            (
                Hosts::unreached("laptop isn't connected"),
                "warning: retire zpr-1 on laptop: laptop isn't connected; the next feed tries again",
                0,
            ),
            (
                Hosts::answering_with(crate::host_loop::requests::Done::not_connected("laptop")),
                "warning: retire zpr-1 on laptop: refused: host laptop is not connected; the next feed tries again",
                0,
            ),
            (
                Hosts::answering(2, "refused: only an owner may reap"),
                "error: retire zpr-1 on laptop: refused: only an owner may reap",
                1,
            ),
        ] {
            let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
            let herdr = herdr();
            let mut ledger = ledger(&[on_laptop("zpr-1")]);
            setup.tasks("");
            setup.touch("done-1");

            let fed = setup.feed_reaching(&herdr, &mut ledger, &hosts);

            assert_eq!(fed.lines[0], line, "{:?}", fed.lines);
            assert_eq!(fed.code, code, "{:?}", fed.lines);
            let summary = format!(
                "prs: 0 retired, 0 added, 0 skipped, {code} error{}",
                match code {
                    1 => "",
                    _ => "s",
                }
            );
            assert_eq!(fed.lines.last(), Some(&summary));
            let reap = Request::Reap {
                member: "zpr-1".into(),
                created: Some(on_laptop("zpr-1").created),
                outcome: Outcome::Closed,
                spawned: false,
            };
            assert_eq!(hosts.requests(), [sent(reap)]);
            assert!(!ledger.0["zpr-1"].retired);
            assert_eq!(setup.read("log"), None);
        }
    }

    #[test]
    fn feed_sends_nothing_to_another_host_until_its_caller_sends_what_it_left() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut interrupted = on_laptop("zpr-2");
        let exited = Process { pid: 8, start: 80 };
        interrupted.after_merge = Some(AfterMerge::Pending { owner: exited });
        let mut ledger = ledger(&[on_laptop("zpr-1"), interrupted]);
        setup.tasks("");
        setup.touch("done-1");
        let hosts = Hosts::answering(0, "retired zpr-1; tab closed");
        let req = FeedRequest {
            elsewhere: Some(&hosts),
            reserve: None,
            ..setup.request(false, None)
        };

        let mut unsent = Unsent::default();
        let mut fed = super::feed(
            &herdr,
            &mut ledger,
            &setup.paths(),
            &req,
            Some("w1"),
            &mut unsent,
        )
        .unwrap();
        let sent_in_feed = hosts.requests();
        send_elsewhere(&req, &mut fed, &mut unsent);

        assert_eq!(sent_in_feed, []);
        assert_eq!(
            fed.lines,
            [
                "retired zpr-1; tab closed",
                "after_merge zpr-2: interrupted",
                "prs: 1 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        let why = "the feed running it exited before noting an outcome";
        assert_eq!(
            hosts.requests(),
            [
                sent(Request::Reap {
                    member: "zpr-1".into(),
                    created: Some(on_laptop("zpr-1").created),
                    outcome: Outcome::Closed,
                    spawned: false,
                }),
                sent(Request::Note {
                    member: "zpr-2".into(),
                    created: Some(on_laptop("zpr-1").created),
                    text: format!(
                        "after_merge interrupted: {why}; check what ran and finish its commands by hand"
                    ),
                }),
            ]
        );
        assert_eq!(fed.code, 0);
    }

    #[test]
    fn once_a_host_leaves_a_request_unanswered_a_feed_sends_it_nothing_more_but_still_sends_others()
    {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let numbered = |name: &str, host: &str, number: &str| AgentRecord {
            host: Some(host.into()),
            params: Some([("number".to_string(), number.to_string())].into()),
            ..on_laptop(name)
        };
        let mut ledger = ledger(&[
            numbered("zpr-1", "laptop", "1"),
            numbered("zpr-2", "laptop", "2"),
            numbered("zpr-3", "laptop", "3"),
            numbered("zpr-4", "tower", "4"),
        ]);
        setup.tasks("");
        for done in ["done-1", "done-2", "merged-3", "done-4"] {
            setup.touch(done);
        }
        let hosts = Hosts {
            silent: true,
            ..Hosts::unreached("the host hasn't answered yet")
        };

        let fed = setup.feed_reaching(&herdr, &mut ledger, &hosts);

        let unanswered = "the host hasn't answered yet";
        let skipped = "not sent, as laptop left an earlier request of this feed unanswered";
        assert_eq!(
            fed.lines,
            [
                format!("warning: retire zpr-1 on laptop: {unanswered}; the next feed tries again"),
                format!("warning: retire zpr-2 on laptop: {skipped}; the next feed tries again"),
                format!("warning: retire zpr-4 on tower: {unanswered}; the next feed tries again"),
                "prs: 0 retired, 0 added, 0 skipped, 0 errors".to_string(),
                "after_merge zpr-3: ok".to_string(),
                format!("warning: note to zpr-3's mailbox on laptop: {skipped}"),
            ]
        );
        let sent_to: Vec<String> = hosts.requests().into_iter().map(|(_, h, _)| h).collect();
        assert_eq!(sent_to, ["laptop", "tower"]);
    }

    #[test]
    fn a_dry_run_frees_no_slot_for_a_finished_remote_member_as_the_real_run_frees_none() {
        let setup = Setup::with_done("printf '7\\n'", 1, "test -f done-{number}");
        setup.touch("done-1");
        let herdr = herdr().with_agent("zpr-2");
        let mut local = member("zpr-2", Some("prs"), false);
        local.params = Some([("number".to_string(), "2".to_string())].into());
        let mut ledger = ledger(&[on_laptop("zpr-1"), local]);
        let hosts = Hosts::answering(0, "retired zpr-1; tab closed");
        let dry_run = FeedRequest {
            elsewhere: Some(&hosts),
            ..setup.request(true, None)
        };

        let dry = feed_through(&herdr, &mut ledger, &setup.paths(), &dry_run).unwrap();
        let real = setup.feed_reaching(&herdr, &mut ledger, &hosts);

        assert_eq!(
            dry.lines,
            [
                "would retire zpr-1",
                "still open zpr-2",
                "skipped: no slot zpr-7",
                "prs: 1 would retire, 0 would add, 1 skipped, 0 errors",
            ]
        );
        assert_eq!(
            real.lines,
            [
                "retired zpr-1; tab closed",
                "still open zpr-2",
                "skipped: no slot zpr-7",
                "prs: 1 retired, 0 added, 1 skipped, 0 errors",
            ]
        );
    }

    #[test]
    fn a_note_after_a_long_after_merge_names_the_run_that_merged_not_one_that_took_its_name() {
        let setup = Setup::after_merge(r#"["true"]"#, "");
        let merged = on_laptop("zpr-1");
        let newer = AgentRecord {
            created: "2026-12-20T00:00:00Z".into(),
            ..merged.clone()
        };
        let hosts = Hosts::answering(0, "");
        let req = FeedRequest {
            elsewhere: Some(&hosts),
            ..setup.request(false, None)
        };
        let mut fed = pending_fed(&setup, &["true"], &[]);
        fed.pending.as_mut().unwrap().members = vec![merged.clone()];

        run_after_merge(&mut ledger(&[newer]), &req, &mut fed).unwrap();

        assert_eq!(
            hosts.requests(),
            [sent(Request::Note {
                member: "zpr-1".into(),
                created: Some(merged.created),
                text: "after_merge ok".into(),
            })]
        );
    }

    #[test]
    fn a_note_unsent_to_a_remote_members_host_is_a_warning_and_none_is_kept_here() {
        for (hosts, why) in [
            (
                Hosts::unreached("the authority can't be reached"),
                "the authority can't be reached",
            ),
            (
                Hosts::answering_with(crate::host_loop::requests::Done::not_connected("laptop")),
                "refused: host laptop is not connected",
            ),
        ] {
            let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
            let herdr = herdr();
            let mut ledger = ledger(&[on_laptop("zpr-1")]);
            setup.tasks("");
            setup.touch("merged-1");

            let fed = setup.feed_reaching(&herdr, &mut ledger, &hosts);

            assert_eq!(
                fed.lines[1..],
                [
                    "after_merge zpr-1: ok".to_string(),
                    format!("warning: note to zpr-1's mailbox on laptop: {why}"),
                ]
            );
            assert_eq!(fed.code, 0);
            assert!(setup.notes("zpr-1").is_empty());
        }
    }

    #[test]
    fn the_herds_lead_takes_no_slot_and_is_never_checked_or_retired() {
        let setup = Setup::with_done("printf '1\\n'", 1, "touch checked; true");
        let herdr = herdr().with_agent("lead-prs");
        let mut lead = member("lead-prs", Some("prs"), false);
        lead.role = Some(crate::ledger::Role::Lead);
        lead.params = Some(Default::default());
        let mut ledger = ledger(&[lead]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ]
        );
        assert!(!ledger.0["lead-prs"].retired);
        assert!(!setup.repo.path().join("checked").exists());
    }

    #[test]
    fn an_attended_member_takes_no_slot_in_feed_or_the_claimable_names() {
        let setup = Setup::new("printf '1\\n'", 1);
        let herdr = herdr().with_agent("grill-9");
        let mut grill = member("grill-9", Some("prs"), false);
        grill.attended = Some(Default::default());
        let mut ledger = ledger(&[grill]);
        let queue = crate::herd::queue(&setup.paths(), "prs").unwrap();

        let names = claimable(&ledger, &setup.paths(), &queue, "prs", &[], "1\n")
            .unwrap()
            .names;
        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(names, ["zpr-1"]);
        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ]
        );
    }

    #[test]
    fn a_slot_false_member_takes_no_slot_in_feed_or_the_claimable_names() {
        let setup = Setup::new("printf '1\\n'", 1);
        let herdr = herdr().with_agent("groom-prs");
        let mut groom = member("groom-prs", Some("prs"), false);
        groom.no_slot = true;
        let mut ledger = ledger(&[groom]);
        let queue = crate::herd::queue(&setup.paths(), "prs").unwrap();

        let names = claimable(&ledger, &setup.paths(), &queue, "prs", &[], "1\n")
            .unwrap()
            .names;
        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(names, ["zpr-1"]);
        assert_eq!(
            fed.lines,
            [
                "added zpr-1",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ]
        );
    }

    #[test]
    fn dry_run_counts_no_slot_freed_by_a_finished_attended_member() {
        let setup = Setup::with_done("printf '1\\n2\\n'", 1, "test -f done-{number}");
        setup.touch("done-9");
        let herdr = herdr().with_agent("zpr-1").with_agent("grill-9");
        let mut worker = member("zpr-1", Some("prs"), false);
        worker.template = Some("pr".into());
        worker.params = Some([("number".to_string(), "1".to_string())].into());
        let grill = AgentRecord {
            name: "grill-9".into(),
            attended: Some(Default::default()),
            params: Some([("number".to_string(), "9".to_string())].into()),
            ..worker.clone()
        };
        let mut ledger = ledger(&[worker, grill]);

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would retire grill-9",
                "still open zpr-1",
                "skipped: exists zpr-1",
                "skipped: no slot zpr-2",
                "prs: 1 would retire, 0 would add, 2 skipped, 0 errors",
            ]
        );
    }

    #[test]
    fn a_member_whose_role_is_from_another_version_is_never_checked_or_retired() {
        let setup = Setup::with_done("printf ''", 1, "touch checked; true");
        let herdr = herdr().with_agent("lh-9");
        let mut unknown = member("lh-9", Some("prs"), false);
        unknown.role = Some(crate::ledger::Role::Unknown("reviewer".into()));
        unknown.params = Some(Default::default());
        let mut ledger = ledger(&[unknown]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "lh-9: left alone, its role is from another loopherd version",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors"
            ]
        );
        assert!(!ledger.0["lh-9"].retired);
        assert!(!setup.repo.path().join("checked").exists());
    }

    #[test]
    fn a_herd_without_a_queue_is_an_error() {
        let setup = Setup::new("echo 1", 1);
        fs::write(
            setup.config.path().join("herds/prs.toml"),
            "repo = \"/r\"\n[template.pr]\nparams = []\nprompt = \"go\"\n",
        )
        .unwrap();
        let err = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap_err();
        assert_eq!(format!("{err:#}"), "herd: prs has no [queue]");
    }

    #[test]
    fn a_routed_queue_spawns_each_task_from_the_template_its_first_word_names() {
        let setup = Setup::routed("printf 'card 1\\nresearch 2\\ncard 3\\n'", 2);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added lh-1",
                "added research-2",
                "skipped: no slot lh-3",
                "prs: 0 retired, 2 added, 1 skipped, 0 errors",
            ]
        );
        assert_eq!(fed.code, 0);
        assert_eq!(
            herdr.prompts(),
            [
                ("lh-1".into(), "build 1".into()),
                ("research-2".into(), "research 2".into())
            ]
        );
        assert_eq!(ledger.0["research-2"].template.as_deref(), Some("research"));
        assert_eq!(
            ledger.0["research-2"].params,
            Some([("card".to_string(), "2".to_string())].into())
        );
    }

    #[test]
    fn a_routed_task_naming_no_listed_template_is_a_bad_line() {
        let setup = Setup::routed("printf 'pr 1\\nresearch\\n7\\ncard 2\\n'", 5);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "error: pr 1: the queue has no template pr (it has: card, research)",
                "error: research: template research takes 1 param (card), got 0",
                "error: 7: the queue has no template 7 (it has: card, research)",
                "added lh-2",
                "prs: 0 retired, 1 added, 0 skipped, 3 errors",
            ]
        );
        assert_eq!(fed.code, LINE_ERRORS_EXIT);
    }

    #[test]
    fn a_routed_task_naming_an_attended_template_is_a_bad_line() {
        let setup = Setup::routed("printf 'research 1\\ncard 2\\n'", 5);
        let herd_file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&herd_file).unwrap().replace(
            "[template.research]\n",
            "[template.research]\nattended = true\n",
        );
        fs::write(&herd_file, herd).unwrap();
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "error: research 1: template research is attended, so only add starts it",
                "added lh-2",
                "prs: 0 retired, 1 added, 0 skipped, 1 error",
            ]
        );
        assert_eq!(fed.code, LINE_ERRORS_EXIT);
    }

    #[test]
    fn a_routed_task_naming_a_slot_false_template_is_a_bad_line() {
        let setup = Setup::routed("printf 'research 1\\ncard 2\\n'", 5);
        let herd_file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&herd_file).unwrap().replace(
            "[template.research]\n",
            "[template.research]\nslot = false\n",
        );
        fs::write(&herd_file, herd).unwrap();
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "error: research 1: template research has slot = false, so only add starts it",
                "added lh-2",
                "prs: 0 retired, 1 added, 0 skipped, 1 error",
            ]
        );
        assert_eq!(fed.code, LINE_ERRORS_EXIT);
    }

    #[test]
    fn a_routed_queue_counts_every_templates_members_under_one_max_and_reaps_each_by_its_own_done()
    {
        let setup = Setup::routed("printf 'card 3\\n'", 2);
        setup.touch("researched-2");
        let herdr = herdr().with_agent("lh-1").with_agent("research-2");
        let mut card = member("lh-1", Some("prs"), false);
        card.template = Some("card".into());
        card.params = Some([("card".to_string(), "1".to_string())].into());
        let mut research = member("research-2", Some("prs"), false);
        research.template = Some("research".into());
        research.params = Some([("card".to_string(), "2".to_string())].into());
        let mut ledger = ledger(&[card, research]);

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "still open lh-1",
                "would retire research-2",
                "would add lh-3 (template card)",
                "prs: 1 would retire, 1 would add, 0 skipped, 0 errors",
            ]
        );
    }

    #[test]
    fn an_invalid_queue_is_an_error() {
        let setup = Setup::new("echo 1", 1);
        for (queue, message) in [
            (
                "template = \"pr\"\ntemplates = [\"pr\"]",
                "queue: set one of template and templates, not both",
            ),
            ("", "queue: set one of template and templates"),
            (
                "template = \"pr\"\nlow_at = 0",
                "queue: low_at must be at least max (1), got 0",
            ),
        ] {
            fs::write(
                setup.config.path().join("herds/prs.toml"),
                format!(
                    "repo = \"/r\"\n[template.pr]\nparams = []\nprompt = \"go\"\n\
                     [queue]\n{queue}\nsource = \"echo 1\"\nmax = 1\n"
                ),
            )
            .unwrap();

            let err = setup
                .feed(&herdr(), &mut MemLedger::default(), false)
                .unwrap_err();

            assert!(format!("{err:#}").ends_with(message), "{err:#}");
        }
    }

    #[test]
    fn a_second_default_herd_on_the_repo_is_an_error() {
        let setup = Setup::new("echo 1", 1);
        let herds = setup.config.path().join("herds");
        let prs = fs::read_to_string(herds.join("prs.toml")).unwrap();
        fs::write(herds.join("prs.toml"), format!("default = true\n{prs}")).unwrap();
        let repo = setup.repo.path().display().to_string();
        fs::write(
            herds.join("cards.toml"),
            format!("default = true\nrepo = {repo:?}\n"),
        )
        .unwrap();

        let err = setup
            .feed(&herdr(), &mut MemLedger::default(), false)
            .unwrap_err();

        let message = format!("default: herd cards also sets default = true for repo {repo}");
        assert!(format!("{err:#}").ends_with(&message), "{err:#}");
    }

    #[test]
    fn a_routed_queues_claimable_names_each_tasks_member_whatever_its_template() {
        let setup = Setup::routed("printf 'research 1\\nnope 2\\ncard 2\\ncard 3\\n'", 2);
        let paths = setup.paths();
        let queue = crate::herd::queue(&paths, "prs").unwrap();

        let (tasks, _) = run_source(&queue, Duration::from_secs(1)).unwrap();
        let names = claimable(&MemLedger::default(), &paths, &queue, "prs", &[], &tasks)
            .unwrap()
            .names;

        assert_eq!(names, ["research-1", "lh-2"]);
    }

    #[test]
    fn the_documented_routed_queue_sends_wayfinding_cards_to_their_own_template_on_the_herds_branches()
     {
        let setup = Setup::documented_routed(
            "LH-7\\tBacklog\\tready-for-agent,impl:feat\\tA feature\\n\
             LH-8\\tBacklog\\tready-for-agent,wayfinding:research\\tA question\\n\
             LH-9\\tBacklog\\tready-for-agent,wayfinding:grilling\\tA grilling\\n\
             LH-10\\tBacklog\\tready-for-agent,impl:fix,need-human\\tStuck\\n",
        );

        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), true)
            .unwrap();

        assert_eq!(
            fed.lines,
            [
                "would add lh-7 (template card)",
                "would add research-8 (template wayfinding)",
                "prs: 0 would retire, 2 would add, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(
            setup.documented_checkouts(),
            [
                Some(Checkout::Branch("feat/LH-7-a-feature".into())),
                Some(Checkout::Branch("docs/LH-8-a-question".into())),
            ]
        );
    }

    #[test]
    fn the_documented_routed_queue_sends_grill_batch_cards_to_the_grill_batch_template_and_leaves_interactive_grills_to_the_human()
     {
        let setup = Setup::documented_routed(
            "LH-9\\tBacklog\\twayfinding:grilling\\tLive grill\\n\
             LH-11\\tBacklog\\twayfinding:grilling,grill:batch\\tBatch the grill\\n\
             LH-12\\tBacklog\\twayfinding:grilling,grill:batch,need-human\\tWaiting on the human\\n\
             LH-13\\tBacklog\\twayfinding:grilling,grill:batch,blocked\\tBlocked grill\\n\
             LH-14\\tBacklog\\timpl:feat\\tNot ready\\n",
        );

        let fed = setup
            .feed(&herdr(), &mut MemLedger::default(), true)
            .unwrap();

        assert_eq!(
            fed.lines,
            [
                "would add grill-batch-11 (template grill-batch)",
                "prs: 0 would retire, 1 would add, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(
            setup.documented_checkouts(),
            [Some(Checkout::Branch("docs/LH-11-batch-the-grill".into()))]
        );
    }

    #[test]
    fn the_documented_grill_batch_template_is_done_once_its_card_waits_on_the_human_in_backlog() {
        let setup = Setup::documented_routed("");
        let mut members = vec![];
        for (card, list, labels) in [
            (
                "11",
                "Backlog",
                "wayfinding:grilling, grill:batch, need-human",
            ),
            ("12", "In Progress", "wayfinding:grilling, grill:batch"),
            ("13", "Backlog", "wayfinding:grilling, grill:batch"),
            ("14", "Done", "wayfinding:grilling, grill:batch"),
        ] {
            fs::write(
                setup.repo.path().join(format!("show-LH-{card}")),
                format!(
                    "LH-{card}: A grill\nurl: u\nlist: {list}\nlabels: {labels}\n\nneed-human\n"
                ),
            )
            .unwrap();
            let mut grill = member(&format!("grill-batch-{card}"), Some("prs"), false);
            grill.template = Some("grill-batch".into());
            grill.params = Some(
                [("card", card), ("type", "docs"), ("slug", "a-grill")]
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .into(),
            );
            members.push(grill);
        }
        let herdr = herdr()
            .with_agent("grill-batch-11")
            .with_agent("grill-batch-12")
            .with_agent("grill-batch-13")
            .with_agent("grill-batch-14");

        let fed = setup.feed(&herdr, &mut ledger(&members), true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would retire grill-batch-11",
                "still open grill-batch-12",
                "still open grill-batch-13",
                "would retire grill-batch-14",
                "prs: 2 would retire, 0 would add, 0 skipped, 0 errors",
            ]
        );
    }

    #[test]
    fn a_reaped_grill_batch_restarts_on_its_answered_card_only_once_released() {
        let setup = Setup::documented_routed(
            "LH-11\\tBacklog\\twayfinding:grilling,grill:batch\\tBatch the grill\\n",
        );
        let mut reaped = member("grill-batch-11", Some("prs"), true);
        reaped.template = Some("grill-batch".into());

        let unreleased = setup
            .feed(&herdr(), &mut ledger(&[reaped.clone()]), true)
            .unwrap();
        reaped.released_at = Some("2026-11-21T12:00:00Z".into());
        let released = setup.feed(&herdr(), &mut ledger(&[reaped]), true).unwrap();

        assert_eq!(
            unreleased.lines,
            [
                "skipped: exists grill-batch-11",
                "prs: 0 would retire, 0 would add, 1 skipped, 0 errors",
            ]
        );
        assert_eq!(
            released.lines,
            [
                "would add grill-batch-11 (template grill-batch)",
                "prs: 0 would retire, 1 would add, 0 skipped, 0 errors",
            ]
        );
    }

    /// `documented_routed` over a checkout with an origin, so a feed clones for real.
    fn documented_routed_with_origin(cards: &str, root: &Path) -> (Setup, PathBuf) {
        let setup = Setup::documented_routed(cards);
        let repo = crate::worktree::testing::repo_with_origin(root);
        fs::rename(setup.repo.path().join("scripts"), repo.join("scripts")).unwrap();
        let file = setup.config.path().join("herds/prs.toml");
        let herd = fs::read_to_string(&file).unwrap().replace(
            &format!("repo = {:?}\n", setup.repo.path().display().to_string()),
            &format!("repo = {repo:?}\n"),
        );
        fs::write(&file, format!("{herd}\n[worker]\nsandbox = \"off\"\n")).unwrap();
        (setup, repo)
    }

    /// Asserts that herd `prs`, whose repo is `clone`, is refused by a feed and
    /// a dry run, paused or not, with none of its commands run in `clone`.
    fn assert_feed_refuses_clone(clone: &Path, records: &[AgentRecord]) {
        let setup = Setup::new("true", 1);
        let herd = format!(
            "repo = {clone:?}\n[template.pr]\nparams = [\"number\"]\nname = \"zpr-{{number}}\"\n\
             prompt = \"go\"\ndone = \"touch ran-done; false\"\nlocks = \"touch ran-locks\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"touch ran-source; echo 2\"\nmax = 5\n"
        );
        fs::write(setup.config.path().join("herds/prs.toml"), herd).unwrap();
        let mut worker = member("zpr-1", Some("prs"), false);
        worker.template = Some("pr".into());
        worker.params = Some([("number".to_string(), "1".to_string())].into());
        let records = [records, &[worker]].concat();
        for paused in [false, true] {
            if paused {
                pause_herd(&setup);
            }
            for dry_run in [true, false] {
                let herdr = herdr();
                let mut ledger = ledger(&records);
                let before = ledger.0.clone();

                let err = setup.feed(&herdr, &mut ledger, dry_run).unwrap_err();

                assert!(
                    format!("{err:#}").contains("is a member's clone, not a main checkout"),
                    "paused {paused}, dry run {dry_run}: {err:#}"
                );
                for ran in ["ran-source", "ran-done", "ran-locks"] {
                    assert!(!clone.join(ran).exists(), "{ran} in the clone");
                }
                assert_eq!(ledger.0, before);
                assert!(herdr.tabs().is_empty());
            }
        }
    }

    #[test]
    fn a_member_clone_as_the_herds_repo_is_refused_before_any_queue_command_runs_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        assert_feed_refuses_clone(&clone, &[]);

        crate::worktree::testing::git_in(&clone, &["config", "--unset", "loopherd.checkout"]);
        let mut recorded = AgentRecord {
            repo,
            worktree: Some(clone.clone()),
            ..member("x", Some("issues"), true)
        };
        assert_feed_refuses_clone(&clone, std::slice::from_ref(&recorded));

        fs::rename(clone.join(".git"), root.path().join("moved-git")).unwrap();
        recorded.retired = false;
        assert_feed_refuses_clone(&clone, &[recorded]);
    }

    #[test]
    fn a_herds_repo_that_is_no_git_checkout_still_feeds_beside_a_recorded_clone() {
        let root = tempfile::tempdir().unwrap();
        let setup = Setup::new("echo 1", 1);
        let recorded = AgentRecord {
            repo: root.path().join("proj"),
            worktree: Some(root.path().to_path_buf()),
            ..member("x", Some("issues"), false)
        };

        let fed = setup.feed(&herdr(), &mut ledger(&[recorded]), true);

        assert_eq!(fed.unwrap().lines[0], "would add zpr-1 (template pr)");
    }

    fn attended_grill_on(repo: &Path, branch: &str) -> AgentRecord {
        AgentRecord {
            repo: repo.to_path_buf(),
            worktree: Some(crate::worktree::ensure_worktree(repo, branch, None).unwrap()),
            branch: Some(branch.into()),
            template: Some("grill".into()),
            attended: Some(crate::ledger::Attended { return_pane: None }),
            ..member("grill-11", Some("prs"), false)
        }
    }

    #[test]
    fn a_batch_card_whose_worktree_an_attended_grill_is_in_is_skipped_until_the_grill_is_retired() {
        let root = tempfile::tempdir().unwrap();
        let (setup, repo) = documented_routed_with_origin(
            "LH-11\\tBacklog\\twayfinding:grilling,grill:batch\\tBatch the grill\\n",
            root.path(),
        );
        let grill = attended_grill_on(&repo, "docs/LH-11-batch-the-grill");
        let clone = grill.worktree.clone().unwrap();
        let herdr = herdr().with_agent_at("grill-11", "w1:p9", &clone);
        let mut held = ledger(std::slice::from_ref(&grill));
        let skipped = [
            format!(
                "skipped: grill-batch-11's worktree {} is in use by grill-11",
                clone.display()
            ),
            "prs: 0 would retire, 0 would add, 1 skipped, 0 errors".into(),
        ];

        let dry = setup.feed(&herdr, &mut held, true).unwrap();
        let fed = setup.feed(&herdr, &mut held, false).unwrap();
        let retired = AgentRecord {
            retired: true,
            ..grill
        };
        let after = setup.feed(&herdr, &mut ledger(&[retired]), true).unwrap();

        assert_eq!(dry.lines, skipped);
        assert_eq!(fed.lines[0], skipped[0]);
        assert_eq!(fed.code, 0);
        assert!(!held.entries().unwrap().contains_key("grill-batch-11"));
        assert_eq!(
            after.lines[0],
            "would add grill-batch-11 (template grill-batch)"
        );
    }

    #[test]
    fn after_merge_runs_once_in_order_in_the_repo_the_first_time_merged_passes() {
        let setup = Setup::after_merge(r#"["echo one >> log", "echo two >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        let unmerged = setup.feed(&herdr, &mut ledger, false).unwrap();
        setup.touch("merged-1");
        let merged = setup.feed(&herdr, &mut ledger, false).unwrap();
        let again = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(unmerged.lines[0], "still open zpr-1");
        assert_eq!(
            merged.lines,
            [
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
                "after_merge zpr-1: ok",
            ]
        );
        assert_eq!(merged.code, 0);
        assert_eq!(again.lines[0], "still open zpr-1");
        assert_eq!(setup.read("log").unwrap(), "one\ntwo\n");
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
        assert_eq!(setup.notes("zpr-1"), ["after_merge ok"]);
    }

    #[test]
    fn after_merge_runs_before_the_done_check_reaps_the_member_and_never_again() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        setup.touch("done-1");

        let first = setup.feed(&herdr, &mut ledger, false).unwrap();
        let second = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            first.lines,
            [
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
                "after_merge zpr-1: ok",
            ]
        );
        assert!(
            second.lines[0].starts_with("retired zpr-1"),
            "{:?}",
            second.lines
        );
        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(setup.read("log").unwrap(), "ran\n");
    }

    /// A herd whose merged check prints the PRs listed in `prs-<n>`.
    fn naming_prs(done: &str) -> Setup {
        let checks = format!("done = \"{done}\"\nmerged = \"cat prs-{{number}} | grep .\"\n");
        Setup::after_merge_checks(r#"["echo ran >> log"]"#, &checks, "")
    }

    fn write_prs(setup: &Setup, prs: &str) {
        fs::write(setup.repo.path().join("prs-1"), prs).unwrap();
    }

    #[test]
    fn after_merge_runs_again_when_a_members_later_pr_merges_before_it_is_reaped() {
        let setup = naming_prs("test -f done-{number}");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        write_prs(&setup, "1181\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        let between = setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(between.lines[0], "still open zpr-1");
        assert_eq!(setup.read("log").unwrap(), "ran\n");

        write_prs(&setup, "1195\n1181\n");
        setup.touch("done-1");
        let later = setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(later.lines.last().unwrap(), "after_merge zpr-1: ok");
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(setup.read("log").unwrap(), "ran\nran\n");
        assert_eq!(setup.notes("zpr-1"), ["after_merge ok", "after_merge ok"]);

        setup.feed(&herdr, &mut ledger, false).unwrap();
        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Merged));
        assert_eq!(setup.read("log").unwrap(), "ran\nran\n");
    }

    #[test]
    fn a_member_whose_only_named_pr_merged_runs_after_merge_once() {
        let setup = naming_prs("test -f done-{number}");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        write_prs(&setup, "1181\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        setup.feed(&herdr, &mut ledger, false).unwrap();
        setup.touch("done-1");

        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(setup.read("log").unwrap(), "ran\n");
        assert_eq!(setup.notes("zpr-1"), ["after_merge ok"]);
    }

    #[test]
    fn a_dry_run_says_a_later_merge_would_run_after_merge_and_records_nothing() {
        let setup = naming_prs("exit 0");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        write_prs(&setup, "1181\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        write_prs(&setup, "1181\n1195\n");
        let before = ledger.0.clone();

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines[0],
            "would run after_merge for zpr-1: echo ran >> log"
        );
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn a_later_pr_merging_between_the_merged_and_done_checks_keeps_the_member() {
        let setup = naming_prs("test -f last-{number} && echo 1195 >> prs-{number}");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        write_prs(&setup, "1181\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        setup.touch("last-1");

        let kept = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            kept.lines[0],
            "kept zpr-1: it merged after its merged check ran; after_merge runs next feed"
        );
        setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(setup.read("log").unwrap(), "ran\nran\n");
    }

    /// A herd `prs` whose `merged` is `check`, run with a fake `gh` that answers
    /// `--search` from the repo's `searched.json` and any other list from `listed.json`.
    fn documented_merged_check(check: &str) -> Setup {
        let setup = Setup::new("true", 1);
        let bin = setup.repo.path().join("bin");
        fs::create_dir(&bin).unwrap();
        crate::test_fakes::executable(
            &bin.join("gh"),
            r#"#!/bin/sh
[ "$1 $2" = "auth token" ] && { echo "tok-$4"; exit 0; }
[ "$1 $2 $GH_TOKEN" = "pr list tok-snuedev" ] || { echo "unexpected $*" >&2; exit 1; }
prs=listed.json
for arg in "$@"; do
  [ "$arg" = --search ] && prs=searched.json
  [ "$prev" = --jq ] && filter=$arg
  prev=$arg
done
jq -r "$filter" < "$prs"
"#,
        );
        let merged = format!(
            "PATH={}:\"$PATH\"; {}",
            crate::shell::quote(&bin.display().to_string()),
            check.replace("<gh-user>", "snuedev")
        );
        fs::write(
            setup.config.path().join("herds/prs.toml"),
            format!(
                "repo = {:?}\nafter_merge = [\"echo ran >> log\"]\n\
                 [template.card]\nparams = [\"card\", \"type\", \"slug\"]\nname = \"lh-{{card}}\"\n\
                 branch = \"{{type}}/LH-{{card}}-{{slug}}\"\nprompt = \"go\"\n\
                 done = \"true\"\nmerged = {}\n\
                 [queue]\ntemplate = \"card\"\nsource = \"true\"\nmax = 1\n",
                setup.repo.path().display().to_string(),
                toml::Value::from(merged),
            ),
        )
        .unwrap();
        setup
    }

    /// Each `merged` line of the loopherd-cards examples, commented out or not.
    fn documented_merged_checks() -> Vec<String> {
        [
            include_str!("../docs/examples/loopherd-cards-lead.toml"),
            include_str!("../docs/examples/loopherd-cards-routed.toml"),
            include_str!("../docs/examples/loopherd-cards-grill.toml"),
        ]
        .iter()
        .flat_map(|example| example.lines())
        .map(|line| line.trim_start_matches("# "))
        .filter(|line| line.starts_with("merged = "))
        .map(|line| {
            let table: toml::Table = line.parse().unwrap();
            table["merged"].as_str().unwrap().to_string()
        })
        .collect()
    }

    #[test]
    fn the_documented_merged_checks_see_a_stacks_merges_before_or_without_githubs_search() {
        const STACK: &str = r#"[{"number": 7, "headRefName": "fix/LH-12-base"},
            {"number": 8, "headRefName": "fix/LH-12-top"}]"#;
        const OTHERS: &str = r#"[{"number": 9, "headRefName": "fix/LH-123-other"},
            {"number": 10, "headRefName": "feat/LH-12-other"}]"#;
        let checks = documented_merged_checks();
        assert_eq!(checks.len(), 4);
        for check in checks {
            for (listed, searched, merged) in [
                (STACK, "[]", &[7, 8][..]),
                (OTHERS, STACK, &[7, 8]),
                (OTHERS, "[]", &[]),
            ] {
                let setup = documented_merged_check(&check);
                fs::write(setup.repo.path().join("listed.json"), listed).unwrap();
                fs::write(setup.repo.path().join("searched.json"), searched).unwrap();
                let mut lh_12 = member("lh-12", Some("prs"), false);
                lh_12.template = Some("card".into());
                lh_12.branch = Some("fix/LH-12-base".into());
                lh_12.params = Some(
                    [("card", "12"), ("type", "fix"), ("slug", "base")]
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .into(),
                );
                let mut ledger = ledger(&[lh_12]);

                let fed = setup.feed(&herdr(), &mut ledger, false).unwrap();

                let case = format!("{check}\n{listed}\n{searched}\n{:?}", fed.lines);
                assert_eq!(
                    ledger.0["lh-12"].merged_prs,
                    merged.iter().copied().collect(),
                    "{case}"
                );
                assert_eq!(setup.read("log").is_some(), !merged.is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn a_member_whose_merged_check_stops_naming_its_merges_is_kept_with_a_warning() {
        let setup = naming_prs("exit 0");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        write_prs(&setup, "1181\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        write_prs(&setup, "");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines[0],
            "warning: merged check failed zpr-1: it finds no merge, though it named these \
             merged PRs before: 1181; keeping it until its merges can be read"
        );
        assert!(!ledger.0["zpr-1"].retired);
    }

    #[test]
    fn merges_first_named_after_after_merge_was_noted_count_as_run() {
        let setup = naming_prs("test -f done-{number}");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        ledger.0.get_mut("zpr-1").unwrap().after_merge = Some(AfterMerge::Noted);
        write_prs(&setup, "1181\n");

        let adopted = setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(
            adopted.lines[0],
            "after_merge zpr-1: counted as run for 1181"
        );
        assert_eq!(setup.read("log"), None);

        write_prs(&setup, "1181\n1195\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(setup.read("log").unwrap(), "ran\n");
    }

    #[test]
    fn a_paused_herd_still_runs_after_merge() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        pause_herd(&setup);
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines.last().unwrap(), "after_merge zpr-1: ok");
        assert!(
            fed.lines.iter().any(|l| l.starts_with("prs paused ")),
            "{:?}",
            fed.lines
        );
        assert_eq!(setup.read("log").unwrap(), "ran\n");
    }

    #[test]
    fn dry_run_prints_the_after_merge_commands_and_runs_none() {
        let setup = Setup::after_merge(r#"["echo one >> log", "echo two >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        let before = ledger.0.clone();

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(
            fed.lines,
            [
                "would run after_merge for zpr-1: echo one >> log; echo two >> log",
                "prs: 0 would retire, 0 would add, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(setup.read("log"), None);
        assert_eq!(ledger.0, before);
        assert!(setup.notes("zpr-1").is_empty());
    }

    #[test]
    fn a_failing_after_merge_command_stops_the_rest_and_notes_its_exit_and_last_20_lines() {
        let failing = "seq 1 25; echo oops >&2; exit 3";
        let setup = Setup::after_merge(
            &format!(r#"["echo one >> log", "{failing}", "echo three >> log"]"#),
            "",
        );
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "prs: 0 retired, 0 added, 0 skipped, 0 errors".to_string(),
                format!("after_merge zpr-1: failed: `{failing}` exit 3"),
            ]
        );
        assert_eq!(fed.code, 1);
        assert_eq!(setup.read("log").unwrap(), "one\n");
        let tail: Vec<String> = (7..=25).map(|n| n.to_string()).collect();
        assert_eq!(
            setup.notes("zpr-1"),
            [format!(
                "after_merge failed: `{failing}` exit 3\n{}\noops",
                tail.join("\n")
            )]
        );
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
    }

    #[test]
    fn a_timed_out_after_merge_command_still_notes_its_output() {
        let setup = Setup::after_merge(r#"["echo started; sleep 30"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        let why = "`echo started; sleep 30` timed out after 2s";
        assert_eq!(fed.lines[1], format!("after_merge zpr-1: failed: {why}"));
        assert_eq!(
            setup.notes("zpr-1"),
            [format!("after_merge failed: {why}\nstarted")]
        );
    }

    #[test]
    fn a_failed_commands_note_keeps_only_the_end_of_a_huge_line() {
        let command = "head -c 100000 /dev/zero | tr '\\\\0' x; exit 1";
        let setup = Setup::after_merge(&format!(r#"["{command}"]"#), "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");

        setup.feed(&herdr, &mut ledger, false).unwrap();

        let notes = setup.notes("zpr-1");
        let (head, tail) = notes[0].split_once('\n').unwrap();
        assert!(head.starts_with("after_merge failed: "), "{head}");
        assert_eq!(tail, format!("…{}", "x".repeat(TAIL_BYTES)));
    }

    #[test]
    fn a_second_feed_keeps_a_member_whose_after_merge_is_still_running() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        setup.touch("done-1");
        let req = setup.request(false, None);

        let mut first = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();
        let second = setup.feed(&herdr, &mut ledger, false).unwrap();
        run_after_merge(&mut ledger, &req, &mut first).unwrap();

        assert_eq!(
            second.lines,
            [
                "after_merge zpr-1: running in feed 7",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert!(!ledger.0["zpr-1"].retired, "retired before its note");
        assert_eq!(setup.notes("zpr-1"), ["after_merge ok"]);
        assert_eq!(setup.read("log").unwrap(), "ran\n");

        let third = setup.feed(&herdr, &mut ledger, false).unwrap();
        assert!(ledger.0["zpr-1"].retired, "{:?}", third.lines);
    }

    #[test]
    fn a_feed_finding_after_merge_left_by_a_dead_feed_notes_it_interrupted_and_runs_nothing() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        setup.touch("done-1");
        let reused_pid = Process {
            pid: OWNER.pid,
            start: OWNER.start + 1,
        };
        let pending = Some(AfterMerge::Pending { owner: reused_pid });
        ledger.0.get_mut("zpr-1").unwrap().after_merge = pending.clone();

        let dry = setup.feed(&herdr, &mut ledger, true).unwrap();
        assert_eq!(dry.lines[0], "would note after_merge zpr-1: interrupted");
        assert_eq!(ledger.0["zpr-1"].after_merge, pending);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "after_merge zpr-1: interrupted",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert_eq!(
            setup.notes("zpr-1"),
            [
                "after_merge interrupted: the feed running it exited before noting an outcome; \
                 check what ran and finish its commands by hand"
            ]
        );
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
        assert_eq!(setup.read("log"), None);

        setup.feed(&herdr, &mut ledger, false).unwrap();
        assert!(ledger.0["zpr-1"].retired);
    }

    #[test]
    fn a_feed_leaves_a_member_whose_after_merge_state_it_doesnt_know() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        setup.touch("done-1");
        let unknown = Some(AfterMerge::Unknown("skipped".into()));
        ledger.0.get_mut("zpr-1").unwrap().after_merge = unknown.clone();

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "after_merge zpr-1: left alone, its state is from another loopherd version",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0["zpr-1"].after_merge, unknown);
        assert_eq!(setup.read("log"), None);
    }

    /// The request [`Setup::request`] makes, with notes going to `mailboxes`.
    fn request_to(mailboxes: PathBuf, dry_run: bool, pane: Option<&str>) -> FeedRequest<'static> {
        let state = mailboxes.parent().unwrap().to_path_buf();
        FeedRequest {
            shepherd: Box::leak(Box::new(crate::authority::MemShepherd::default())),
            herd: "prs".into(),
            dry_run,
            ready_timeout: Duration::from_secs(60),
            command_timeout: Duration::from_secs(1),
            own_pane: pane.map(str::to_string),
            own_socket: pane.map(|_| PathBuf::from("/s")),
            mailboxes: Box::leak(Box::new(FileMailboxes::at(&mailboxes))),
            claude_dir: None,
            after_merge_timeout: Duration::from_secs(2),
            after_merge_wait: Duration::from_secs(10),
            owner: OWNER,
            procs: &*LIVE,
            paused: Box::leak(Box::new(crate::authority::MemPaused::default())),
            locks: Box::leak(Box::new(crate::brief_lock::FileLocks::new(&state))),
            lead: None,
            own_lineage: vec![],
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            lfs: &crate::lfs_lock::GitLfs,
            requester: None,
            elsewhere: None,
            reserve: None,
        }
    }

    /// A feed's after_merge of `commands`, left pending for `members`.
    fn pending_fed(setup: &Setup, commands: &[&str], members: &[&str]) -> Fed {
        Fed {
            lines: vec![],
            code: 0,
            pending: Some(Pending {
                repo: setup.repo.path().into(),
                commands: commands.iter().map(|c| c.to_string()).collect(),
                members: members
                    .iter()
                    .map(|m| member(m, Some("prs"), false))
                    .collect(),
            }),
            tally: None,
        }
    }

    /// Runs `fed`'s after_merge with each of its members in the ledger.
    fn run_pending(setup: &Setup, mut fed: Fed) -> Vec<String> {
        let records = fed.pending.as_ref().unwrap().members.clone();
        let req = setup.request(false, None);
        run_after_merge(&mut ledger(&records), &req, &mut fed).unwrap();
        fed.lines
    }

    /// `zpr-1` run again under its name, after the one [`member`] gives.
    fn newer_run(after_merge: Option<AfterMerge>) -> AgentRecord {
        AgentRecord {
            created: "2026-12-20T00:00:00Z".into(),
            after_merge,
            ..member("zpr-1", Some("prs"), false)
        }
    }

    #[test]
    fn a_finished_after_merge_leaves_a_newer_run_of_its_members_name_unchanged() {
        let setup = Setup::new("true", 1);
        let owner = Process { pid: 8, start: 80 };
        for state in [None, Some(AfterMerge::Pending { owner })] {
            for (command, code) in [("true", 0), ("false", 1)] {
                let newer = newer_run(state.clone());
                let mut ledger = ledger(std::slice::from_ref(&newer));
                let mut fed = pending_fed(&setup, &[command], &["zpr-1"]);

                run_after_merge(&mut ledger, &setup.request(false, None), &mut fed).unwrap();

                assert_eq!(ledger.0["zpr-1"], newer, "{command}");
                assert_eq!((fed.lines.len(), fed.code), (1, code), "{:?}", fed.lines);
            }
        }
    }

    #[test]
    fn a_name_reused_during_its_merged_check_runs_after_merge_for_the_merged_run_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let newer = newer_run(None);
        crate::ledger::FileLedger::new(dir.path().join("newer.json"))
            .record(newer.clone())
            .unwrap();
        // The check stands in for a retire and an add while it runs.
        let checks = format!(
            "done = \"false\"\nmerged = \"cd '{}' && cp newer.json ledger.json && echo 7\"\n",
            posix_path(dir.path()).display()
        );
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, &checks, "");
        setup.tasks("");
        let mut ledger = crate::ledger::FileLedger::new(path);
        ledger
            .record(AgentRecord {
                params: Some(Default::default()),
                ..member("zpr-1", Some("prs"), false)
            })
            .unwrap();
        let req = setup.request(false, None);

        let fed = feed_through(&herdr(), &mut ledger, &setup.paths(), &req).unwrap();

        assert_eq!(fed.lines.last().unwrap(), "after_merge zpr-1: ok");
        assert_eq!(setup.read("log").as_deref(), Some("ran\n"));
        assert_eq!(ledger.entries().unwrap()["zpr-1"], newer);
    }

    /// Polls `ready` until it holds, failing after 10s.
    fn wait_for(what: &str, ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "never {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn after_merge_outwaits_a_hold_longer_than_twice_one_commands_limit() {
        let setup = Setup::new("true", 1);
        let mut fed = pending_fed(&setup, &["echo ran >> log"], &["zpr-1"]);
        let mut req = setup.request(false, None);
        // Roomy enough that `echo` finishes within it on a loaded machine.
        req.after_merge_timeout = Duration::from_secs(1);
        let hold = req.after_merge_timeout * 2 + Duration::from_millis(500);
        req.after_merge_wait = Duration::from_secs(10);
        let lock = setup.paths().locks_dir().join("after-merge.lock");
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let held = Lock::try_take(fs::File::create(&lock).unwrap())
            .unwrap()
            .unwrap();

        let releasing = std::thread::spawn(move || {
            std::thread::sleep(hold);
            drop(held);
        });

        let mut ledger = ledger(&[member("zpr-1", Some("prs"), false)]);
        let ran = run_after_merge(&mut ledger, &req, &mut fed);
        releasing.join().unwrap();

        ran.unwrap();
        assert_eq!(setup.read("log").unwrap(), "ran\n");
    }

    #[test]
    fn after_merge_held_past_its_wait_fails_naming_the_lock() {
        let setup = Setup::new("true", 1);
        let mut fed = pending_fed(&setup, &["echo ran >> log"], &["zpr-1"]);
        let mut req = setup.request(false, None);
        req.after_merge_wait = Duration::from_millis(100);
        let lock = setup.paths().locks_dir().join("after-merge.lock");
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let _held = Lock::try_take(fs::File::create(&lock).unwrap())
            .unwrap()
            .unwrap();

        let mut ledger = ledger(&[member("zpr-1", Some("prs"), false)]);
        let e = run_after_merge(&mut ledger, &req, &mut fed).unwrap_err();

        let e = format!("{e:#}");
        assert!(
            e.starts_with(&format!("lock {}: held past 100ms", lock.display())),
            "{e}"
        );
        assert_eq!(setup.read("log"), None, "ran without the lock");
    }

    #[test]
    fn a_second_feeds_after_merge_waits_for_the_first_to_finish() {
        let setup = Setup::new("true", 1);
        let commands = |mark: &str| {
            [
                "mkdir busy".to_string(),
                format!("echo {mark} >> log; touch started-{mark}; sleep 0.3"),
                "rmdir busy".to_string(),
            ]
        };
        let (x, y) = (commands("x"), commands("y"));
        let x: Vec<&str> = x.iter().map(String::as_str).collect();
        let y: Vec<&str> = y.iter().map(String::as_str).collect();

        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| run_pending(&setup, pending_fed(&setup, &x, &["zpr-1"])));
            wait_for("started", || setup.read("started-x").is_some());
            let second = scope.spawn(|| run_pending(&setup, pending_fed(&setup, &y, &["zpr-2"])));
            (first.join().unwrap(), second.join().unwrap())
        });

        assert_eq!(first, ["after_merge zpr-1: ok"]);
        assert_eq!(second, ["after_merge zpr-2: ok"]);
        assert_eq!(setup.read("log").unwrap(), "x\ny\n");
    }

    #[test]
    fn a_feed_holds_the_after_merge_lock_from_its_first_member_to_its_last() {
        let setup = Setup::new("true", 1);
        let members: Vec<String> = (1..=20).map(|n| format!("zpr-{n}")).collect();
        let members: Vec<&str> = members.iter().map(String::as_str).collect();
        let lock = setup.paths().locks_dir().join("after-merge.lock");
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let ran = || setup.read("runs").map_or(0, |runs| runs.lines().count());

        let records: Vec<_> = members
            .iter()
            .map(|m| member(m, Some("prs"), false))
            .collect();
        let mut fed = pending_fed(&setup, &["echo >> runs"], &members);
        let mailboxes = setup.config.path().join("reports");
        // Not scoped: a scope joins its threads even after a failed assert, so a stuck feed would hang.
        let feeding = std::thread::spawn(move || {
            // Generous, so a member slowed by load never times out and skips its run.
            let req = FeedRequest {
                after_merge_timeout: Duration::from_secs(60),
                ..request_to(mailboxes, false, None)
            };
            run_after_merge(&mut ledger(&records), &req, &mut fed).unwrap();
            fed.lines
        });
        let file = fs::File::create(&lock).unwrap();
        // Only bounds a feed that never finishes: 20 `echo`s take milliseconds.
        let limit = Duration::from_secs(300);
        let deadline = std::time::Instant::now() + limit;
        let in_time = || std::time::Instant::now() < deadline;
        // Spins rather than waits: a feed retaking the lock between members wins any waiter.
        // Checked first, so a finished feed has already dropped its lock.
        let free_after = loop {
            assert!(in_time(), "the feed didn't finish within {limit:?}");
            let finished = feeding.is_finished();
            if ran() == 0 && !finished {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            // No yield: under load it lets a lock freed between members go unseen.
            if let Some(_held) = Lock::try_take(file.try_clone().unwrap()).unwrap() {
                break ran();
            }
            assert!(!finished, "the lock never came free");
        };
        while !feeding.is_finished() {
            assert!(in_time(), "the feed didn't finish within {limit:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
        let lines = feeding.join().unwrap();

        let failed: Vec<_> = lines.iter().filter(|l| !l.ends_with(": ok")).collect();
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(
            free_after,
            members.len(),
            "the lock came free between members"
        );
    }

    /// Reports every process gone, after marking `zpr-1`'s after_merge noted
    /// in the ledger at its path, as the feed that owned it would on exiting.
    struct OwnerFinishesFirst(PathBuf);

    impl Procs for OwnerFinishesFirst {
        fn exe(&self, _: u32) -> Option<PathBuf> {
            None
        }
        fn parent(&self, _: u32) -> Option<u32> {
            None
        }
        fn start(&self, _: u32) -> Option<u64> {
            let mut ledger = crate::ledger::FileLedger::new(self.0.clone());
            let noted = member("zpr-1", Some("prs"), false);
            set_after_merge(&mut ledger, &noted, AfterMerge::Noted).unwrap();
            None
        }
        fn cmdline(&self, _: u32) -> Option<Vec<String>> {
            None
        }
        fn resolve(&self, _: u32, _: &str) -> Option<PathBuf> {
            None
        }
    }

    #[test]
    fn a_feed_never_notes_interrupted_an_after_merge_its_owner_noted_meanwhile() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        setup.tasks("");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut ledger = crate::ledger::FileLedger::new(path.clone());
        let owner = Process { pid: 8, start: 80 };
        ledger
            .record(AgentRecord {
                after_merge: Some(AfterMerge::Pending { owner }),
                ..member("zpr-1", Some("prs"), false)
            })
            .unwrap();
        let procs = OwnerFinishesFirst(path);
        let req = FeedRequest {
            procs: &procs,
            ..setup.request(false, None)
        };

        let fed = feed(&herdr(), &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();

        assert_eq!(fed.lines, ["prs: 0 retired, 0 added, 0 skipped, 0 errors"]);
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
        let record = &ledger.entries().unwrap()["zpr-1"];
        assert_eq!(record.after_merge, Some(AfterMerge::Noted));
        assert!(!record.retired);
    }

    #[test]
    fn an_outcome_the_ledger_cant_record_is_printed_and_not_noted() {
        let setup = Setup::new("true", 1);
        let mut fed = pending_fed(&setup, &["true"], &["zpr-1"]);
        let req = setup.request(false, None);

        run_after_merge(&mut MemLedger::default(), &req, &mut fed).unwrap();

        assert_eq!(fed.lines[0], "after_merge zpr-1: ok");
        assert!(
            fed.lines[1].starts_with("warning: ledger: zpr-1: "),
            "{:?}",
            fed.lines
        );
        assert!(fed.lines[1].ends_with("; not noted"), "{:?}", fed.lines);
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
    }

    #[test]
    fn a_merged_check_error_keeps_the_member_and_never_runs_after_merge() {
        let checks = "done = \"exit 0\"\nmerged = \"exit 2\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "warning: merged check failed zpr-1: exit 2; keeping it until after_merge runs",
                "prs: 0 retired, 0 added, 0 skipped, 0 errors",
            ]
        );
        assert!(!ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0["zpr-1"].after_merge, None);
        assert_eq!(setup.read("log"), None);
    }

    #[test]
    fn a_member_done_while_unmerged_retires_without_an_after_merge_warning() {
        let checks = "done = \"exit 0\"\nmerged = \"exit 1\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(fed.lines[0].starts_with("retired zpr-1"), "{:?}", fed.lines);
        assert!(
            !fed.lines.iter().any(|l| l.contains("after_merge")),
            "{:?}",
            fed.lines
        );
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Closed));
        assert_eq!(setup.read("log"), None);

        let later = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            later.lines,
            ["prs: 0 retired, 0 added, 0 skipped, 0 errors"]
        );
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
        assert_eq!(ledger.0["zpr-1"].after_merge, None);
    }

    const LATE: &str = "it merged after its done check retired it, so after_merge never ran for it; run its commands by hand";

    fn retired_unmerged(setup: &Setup, herdr: &FakeHerdr) -> MemLedger {
        let mut ledger = fed_one(setup, herdr);
        setup.touch("done-1");
        setup.feed(herdr, &mut ledger, false).unwrap();
        assert!(ledger.0["zpr-1"].retired);
        ledger
    }

    #[test]
    fn a_member_merging_after_done_retired_it_is_warned_about_once() {
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, BOTH_CHECKS, "");
        let herdr = herdr();
        let mut ledger = retired_unmerged(&setup, &herdr);
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();
        let again = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], format!("warning: zpr-1: {LATE}"));
        assert_eq!(
            setup.notes("zpr-1"),
            [format!("after_merge never ran: {LATE}")]
        );
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
        assert!(
            !again.lines.iter().any(|l| l.contains(LATE)),
            "{:?}",
            again.lines
        );
        assert_eq!(setup.read("log"), None);
    }

    #[test]
    fn a_dry_run_warns_of_a_late_merge_and_records_nothing() {
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, BOTH_CHECKS, "");
        let herdr = herdr();
        let mut ledger = retired_unmerged(&setup, &herdr);
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert_eq!(fed.lines[0], format!("warning: zpr-1: {LATE}"));
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
        assert_eq!(ledger.0["zpr-1"].after_merge, None);

        let real = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(real.lines[0], format!("warning: zpr-1: {LATE}"));
        assert_eq!(
            setup.notes("zpr-1"),
            [format!("after_merge never ran: {LATE}")]
        );
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
    }

    #[test]
    fn a_late_merge_is_not_checked_for_a_member_its_filter_excludes() {
        type Change = fn(&mut AgentRecord);
        let cases: [(&str, Change); 6] = [
            ("released outcome", |r| r.outcome = Some(Outcome::Released)),
            ("retired outcome", |r| r.outcome = Some(Outcome::Retired)),
            ("released", |r| {
                r.released_at = Some(r.retired_at.clone().unwrap());
            }),
            ("another herd", |r| r.herd = Some("other".into())),
            ("a lead", |r| r.role = Some(crate::ledger::Role::Lead)),
            ("already noted", |r| r.after_merge = Some(AfterMerge::Noted)),
        ];
        for (case, change) in cases {
            let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, BOTH_CHECKS, "");
            let herdr = herdr();
            let mut ledger = retired_unmerged(&setup, &herdr);
            let record = ledger.0.get_mut("zpr-1").unwrap();
            change(record);
            let before = record.after_merge.clone();
            setup.touch("merged-1");

            let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

            assert!(
                !fed.lines.iter().any(|l| l.contains(LATE)),
                "{case}: {:?}",
                fed.lines
            );
            assert_eq!(setup.notes("zpr-1"), Vec::<String>::new(), "{case}");
            assert_eq!(ledger.0["zpr-1"].after_merge, before, "{case}");
        }
    }

    #[test]
    fn a_late_merged_check_that_errors_is_warned_as_a_retired_members_on_every_feed() {
        let checks = "done = \"test -f done-{number}\"\n\
                      merged = \"test -f broken && exit 2; test -f merged-{number}\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = retired_unmerged(&setup, &herdr);
        setup.touch("broken");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();
        let again = setup.feed(&herdr, &mut ledger, false).unwrap();

        let warning = "warning: late merged check failed zpr-1 (retired): exit 2";
        assert_eq!(fed.lines[0], warning);
        assert_eq!(again.lines[0], warning);
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
        assert_eq!(ledger.0["zpr-1"].after_merge, None);
    }

    /// A [`MemLedger`] that refuses updates to one member.
    struct RefusesUpdateOf(MemLedger, &'static str);

    impl Ledger for RefusesUpdateOf {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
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
            if name == self.1 {
                anyhow::bail!("disk full")
            }
            self.0.update(name, change)
        }

        fn remove_herd(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&[String]) -> anyhow::Result<()>,
        ) -> anyhow::Result<crate::ledger::RemovedHerd> {
            unreachable!()
        }

        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: std::time::SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.0.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_late_merge_the_ledger_cant_note_is_warned_and_live_after_merges_still_run() {
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, BOTH_CHECKS, "");
        let herdr = herdr();
        let mut mem = retired_unmerged(&setup, &herdr);
        setup.tasks("2\n");
        setup.feed(&herdr, &mut mem, false).unwrap();
        setup.tasks("");
        setup.touch("merged-1");
        setup.touch("merged-2");
        let mut ledger = RefusesUpdateOf(mem, "zpr-1");
        let req = setup.request(false, None);

        let mut fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();
        run_after_merge(&mut ledger, &req, &mut fed).unwrap();

        assert!(
            fed.lines.contains(&format!("warning: zpr-1: {LATE}")),
            "{:?}",
            fed.lines
        );
        assert!(
            fed.lines
                .contains(&"warning: ledger: zpr-1: disk full; not noted".to_string()),
            "{:?}",
            fed.lines
        );
        assert_eq!(setup.notes("zpr-1"), Vec::<String>::new());
        assert_eq!(setup.read("log").as_deref(), Some("ran\n"));
        assert_eq!(ledger.0.0["zpr-2"].after_merge, Some(AfterMerge::Noted));
    }

    #[test]
    fn late_merges_are_checked_after_live_members_and_not_for_one_retired_this_feed() {
        let checks = "done = \"test -f done-{number}\"\n\
                      merged = \"echo {number} >> checked; test -f merged-{number}\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("done-1");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(setup.read("checked").as_deref(), Some("1\n1\n"));
        setup.tasks("2\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        setup.tasks("");
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(fed.lines[0], "still open zpr-2");
        assert_eq!(fed.lines[1], format!("warning: zpr-1: {LATE}"));
    }

    #[test]
    fn a_member_retired_over_a_day_ago_is_no_longer_checked_for_a_late_merge() {
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, BOTH_CHECKS, "");
        let herdr = herdr();
        let mut ledger = retired_unmerged(&setup, &herdr);
        let long_ago = SystemTime::now() - LATE_MERGE_WINDOW - Duration::from_secs(60);
        ledger.0.get_mut("zpr-1").unwrap().retired_at =
            Some(humantime::format_rfc3339_seconds(long_ago).to_string());
        setup.touch("merged-1");

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(
            !fed.lines.iter().any(|l| l.contains(LATE)),
            "{:?}",
            fed.lines
        );
        assert_eq!(ledger.0["zpr-1"].after_merge, None);
    }

    const BOTH_CHECKS: &str =
        "done = \"test -f done-{number}\"\nmerged = \"test -f merged-{number}\"\n";

    #[test]
    fn a_member_retired_with_its_merged_check_passing_ends_merged() {
        let setup = Setup::after_merge_checks("[]", BOTH_CHECKS, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        setup.touch("done-1");

        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Merged));
    }

    #[test]
    fn a_member_retired_with_its_merged_check_failing_ends_closed() {
        let setup = Setup::after_merge_checks("[]", BOTH_CHECKS, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("done-1");

        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Closed));
    }

    #[test]
    fn a_member_retired_from_a_template_without_a_merged_check_ends_closed() {
        let setup = Setup::with_done("cat tasks", 1, "test -f done-{number}");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        setup.tasks("1\n");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        setup.touch("done-1");

        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Closed));
    }

    #[test]
    fn a_member_retired_with_its_merged_check_erroring_ends_closed_with_a_warning() {
        let checks = "done = \"exit 0\"\nmerged = \"exit 2\"\n";
        let setup = Setup::after_merge_checks("[]", checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines[0],
            "warning: merged check failed zpr-1: exit 2; recording it closed"
        );
        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Closed));
    }

    #[test]
    fn a_member_retired_after_its_after_merge_ran_ends_merged() {
        let setup = Setup::after_merge(r#"["echo ran >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        setup.touch("merged-1");
        setup.feed(&herdr, &mut ledger, false).unwrap();
        // The merged check isn't run again once after_merge is noted.
        fs::remove_file(setup.repo.path().join("merged-1")).unwrap();
        setup.touch("done-1");

        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Merged));
    }

    #[test]
    fn a_member_merged_between_its_merged_and_done_checks_ends_merged() {
        let checks = "done = \"touch merged-{number}\"\nmerged = \"test -f merged-{number}\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        let kept = setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(
            kept.lines[0],
            "kept zpr-1: it merged after its merged check ran; after_merge runs next feed"
        );
        assert!(!ledger.0["zpr-1"].retired);
        setup.feed(&herdr, &mut ledger, false).unwrap();
        assert_eq!(setup.read("log").as_deref(), Some("ran\n"));
        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert!(ledger.0["zpr-1"].retired);
        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Merged));
    }

    #[test]
    fn a_member_done_before_its_merged_check_passes_ends_closed() {
        let checks = "done = \"exit 0\"\nmerged = \"exit 1\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(ledger.0["zpr-1"].outcome, Some(Outcome::Closed));
    }

    #[test]
    fn a_template_without_a_merged_check_warns_when_the_herd_has_after_merge() {
        let checks = "done = \"exit 1\"\n";
        let setup = Setup::after_merge_checks(r#"["echo ran >> log"]"#, checks, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines[0],
            "warning: template pr has no merged check, so after_merge never runs for its members"
        );
    }

    /// `ledger` with `lead-prs`, the lead of `herd`, in pane `w1:p0` at `/s`.
    fn with_lead(mut ledger: MemLedger, herd: &str) -> MemLedger {
        let mut lead = member("lead-prs", Some(herd), false);
        lead.pane_id = "w1:p0".into();
        lead.socket = Some("/s".into());
        lead.template = None;
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        ledger
    }

    /// The lines and the member's notes when a feed from the lead's pane
    /// finds `zpr-1` merged, the herd's after_merge being `command` after an
    /// `echo`, and the lead leading `lead_herd`.
    fn held_back(command: &str, lead_herd: &str) -> (Vec<String>, Vec<String>, Setup) {
        let commands = format!(r#"["echo one >> log", "{command}"]"#);
        let setup = Setup::after_merge(&commands, "[lead]\nprompt = \"go\"\n");
        let herdr = herdr();
        let mut ledger = with_lead(fed_one(&setup, &herdr), lead_herd);
        setup.touch("merged-1");

        let fed = setup
            .feed_from(&herdr, &mut ledger, false, Some("w1:p0"))
            .unwrap();

        assert_eq!(
            ledger.0["zpr-1"].after_merge,
            Some(AfterMerge::Noted),
            "{command}"
        );
        assert_eq!(setup.read("log"), None, "{command}");
        let notes = setup.notes("zpr-1");
        (fed.lines, notes, setup)
    }

    #[test]
    fn from_a_leads_pane_after_merge_needing_a_switch_that_is_off_runs_none_and_notes_it() {
        for (command, switch) in [
            ("scripts/install --no-extras", "install"),
            ("git pull --rebase", "rebase"),
            ("gh pr merge 7 --merge", "merge"),
        ] {
            let (lines, notes, _setup) = held_back(command, "prs");

            let why = format!("`{command}` needs the {switch} switch, off in prs's [lead]");
            assert_eq!(lines[0], format!("after_merge zpr-1: not run: {why}"));
            assert_eq!(
                notes,
                [format!(
                    "after_merge not run: {why}; run its commands by hand, or turn {switch} on"
                )]
            );
        }
    }

    #[test]
    fn from_a_leads_pane_commands_no_switch_allows_say_a_lead_can_never_run_them() {
        for (command, denied) in [
            ("loopherd pause prs", "pause"),
            ("loopherd restart zpr-2 --force", "restart --force"),
        ] {
            let (_, notes, _setup) = held_back(command, "prs");

            assert_eq!(
                notes,
                [format!(
                    "after_merge not run: `{command}` is `loopherd {denied}`, which a lead can never run; run its commands by hand"
                )]
            );
        }
    }

    #[test]
    fn from_the_pane_of_a_role_from_another_version_after_merge_is_gated_as_a_leads() {
        let setup = Setup::after_merge(
            r#"["echo one >> log", "gh pr merge 7"]"#,
            "[lead]\nprompt = \"go\"\n",
        );
        let herdr = herdr();
        let mut ledger = with_lead(fed_one(&setup, &herdr), "prs");
        ledger.0.get_mut("lead-prs").unwrap().role =
            Some(crate::ledger::Role::Unknown("reviewer".into()));
        setup.touch("merged-1");

        let fed = setup
            .feed_from(&herdr, &mut ledger, false, Some("w1:p0"))
            .unwrap();

        assert!(
            fed.lines
                .iter()
                .any(|l| l.starts_with("after_merge zpr-1: not run: ")),
            "{:?}",
            fed.lines
        );
        assert_eq!(setup.read("log"), None);
    }

    #[test]
    fn from_a_lead_whose_herd_file_is_unreadable_every_gated_command_is_held_back() {
        let (_, notes, _setup) = held_back("scripts/install", "gone");

        let note = &notes[0];
        assert!(
            note.starts_with(
                "after_merge not run: `scripts/install` needs the install switch, off in gone's [lead] \
                 (its switches couldn't be read, so every switch counts as off: herd: "
            ),
            "{note}"
        );
    }

    #[test]
    fn after_merge_runs_from_a_lead_whose_switch_is_on_or_from_any_other_pane() {
        let commands = r#"["echo one >> log", "scripts/install --no-extras"]"#;
        for (lead, pane) in [
            ("[lead]\nprompt = \"go\"\ninstall = true\n", Some("w1:p0")),
            ("[lead]\nprompt = \"go\"\n", Some("w1:p7")),
            ("[lead]\nprompt = \"go\"\n", None),
        ] {
            let setup = Setup::after_merge(commands, lead);
            let install = setup.repo.path().join("scripts/install");
            fs::create_dir(install.parent().unwrap()).unwrap();
            crate::test_fakes::executable(&install, "#!/bin/sh\necho installed \"$@\" >> log\n");
            let herdr = herdr();
            let mut ledger = with_lead(fed_one(&setup, &herdr), "prs");
            setup.touch("merged-1");

            let fed = setup.feed_from(&herdr, &mut ledger, false, pane).unwrap();

            assert_eq!(fed.lines[1], "after_merge zpr-1: ok", "{lead} {pane:?}");
            assert_eq!(setup.read("log").unwrap(), "one\ninstalled --no-extras\n");
        }
    }

    #[test]
    fn a_feed_run_for_a_lead_gates_after_merge_by_its_launch_records_herd_from_no_pane() {
        let commands = r#"["echo one >> log", "scripts/install"]"#;
        let setup = Setup::after_merge(commands, "[lead]\nprompt = \"go\"\n");
        let herdr = herdr();
        let mut ledger = with_lead(fed_one(&setup, &herdr), "forged");
        setup.touch("merged-1");
        let req = FeedRequest {
            lead: Some(ForLead {
                name: "lead-prs".into(),
                herd: "prs".into(),
                elsewhere: false,
            }),
            ..setup.request(false, None)
        };

        let mut fed = feed(&herdr, &mut ledger, &setup.paths(), &req, Some("w1")).unwrap();
        run_after_merge(&mut ledger, &req, &mut fed).unwrap();

        assert_eq!(
            fed.lines[0],
            "after_merge zpr-1: not run: `scripts/install` needs the install switch, off in prs's [lead]"
        );
        assert_eq!(setup.read("log"), None);
    }

    /// What [`feed`] and [`abandon`] say while they make an answer, before
    /// [`told`](private_names::Answer::told) looks it over. `topsecret` is a
    /// private herd and `zpr-one` its member.
    #[test]
    fn a_feeds_own_lines_mark_each_private_name_they_hold() {
        let setup = Setup::with_template("cat tasks", 9, "branch = \"{number}\"\n");
        setup.tasks("one\nx\n");
        let repo = setup.repo.path().join("repo");
        fs::create_dir(&repo).unwrap();
        crate::lfs_lock::fake::commit_files(&repo, &[("tasks", "one\nx\n")]);
        let herd = setup.config.path().join("herds/prs.toml");
        let own = setup.repo.path().display().to_string();
        let text = fs::read_to_string(&herd).unwrap();
        let text = text.replace(&own, &repo.display().to_string());
        fs::write(&herd, text).unwrap();
        let theirs = setup.repo.path().join("topsecret/x");
        let add = ["worktree", "add", "--quiet", "-b", "x"];
        let at = theirs.to_str().unwrap();
        crate::worktree::testing::git(&repo, &[&add[..], &[at]].concat()).unwrap();

        // No mailbox can be written under a file.
        fs::write(setup.config.path().join("reports"), "").unwrap();
        let machine = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(machine.path(), "topsecret", "zpr-one", "");
        let private = AgentRecord {
            repo: repo.clone(),
            worktree: Some(theirs),
            after_merge: Some(AfterMerge::Pending { owner: OWNER }),
            ..member("zpr-one", Some("topsecret"), false)
        };
        let mut ledger = ledger(&[private]);
        let dry = setup.request(true, None);
        let live = setup.request(false, None);
        let unsent = &mut Unsent::default();

        let said = private_names::answering(&answer, || {
            let mut said = setup.feed(&herdr(), &mut ledger, true).unwrap().lines;
            said.extend(abandon(&mut ledger, &dry, "boom", unsent));
            let mut stuck = crate::ledger::NoUpdate(ledger.clone());
            said.extend(abandon(&mut stuck, &live, "boom", unsent));
            said.extend(abandon(&mut ledger, &live, "boom", unsent));
            said
        });

        let shown = setup.repo.path().join("[private]/x");
        assert_eq!(said[0], "skipped: exists [private]");
        assert_eq!(
            said[1],
            format!(
                "skipped: zpr-x's worktree {} is in use by [private]",
                shown.display()
            )
        );
        assert_eq!(said[3], "would note after_merge [private]: interrupted");
        assert_eq!(
            said[4..],
            [
                "warning: [private]: it failed; after_merge left pending",
                "after_merge [private]: interrupted",
                "warning: note to [private]'s mailbox: it failed",
            ]
        );
    }

    #[test]
    fn an_answer_names_the_host_that_reserved_a_name_whatever_a_private_herd_is_called() {
        let setup = Setup::new("echo 1", 1);
        let machine = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(machine.path(), "tower-2", "bobby", "");
        let authority = Reservations::holding(&[("zpr-1", "tower-2")]);

        let fed = private_names::answering(&answer, || {
            setup.feed_reserving(&herdr(), &mut ledger(&[]), false, &authority)
        });

        let said = answer.told(&fed.lines[0]);
        assert_eq!(said, "skipped zpr-1: reserved by tower-2");
    }

    #[test]
    fn a_failed_feed_notes_interrupted_only_the_after_merge_it_left_pending() {
        let setup = Setup::after_merge(r#"["echo one >> log"]"#, "");
        let herdr = herdr();
        let mut ledger = fed_one(&setup, &herdr);
        let mut other = ledger.0["zpr-1"].clone();
        other.name = "zpr-2".into();
        ledger.0.insert("zpr-2".into(), other);
        let elsewhere = Process { pid: 8, start: 80 };
        for (name, owner) in [("zpr-1", OWNER), ("zpr-2", elsewhere)] {
            ledger.0.get_mut(name).unwrap().after_merge = Some(AfterMerge::Pending { owner });
        }

        let lines = abandon(
            &mut ledger,
            &setup.request(false, None),
            "it failed: boom",
            &mut Unsent::default(),
        );

        assert_eq!(lines, ["after_merge zpr-1: interrupted"]);
        assert_eq!(ledger.0["zpr-1"].after_merge, Some(AfterMerge::Noted));
        assert_eq!(
            ledger.0["zpr-2"].after_merge,
            Some(AfterMerge::Pending { owner: elsewhere })
        );
        assert_eq!(
            setup.notes("zpr-1"),
            [
                "after_merge interrupted: it failed: boom; check what ran and finish its commands by hand"
            ]
        );
    }

    /// Writes a start and a done report for each of `names`, and lists them
    /// idle in herdr, so each waits on the lead.
    fn waiting_on_lead(setup: &Setup, names: &[&str]) -> (FakeHerdr, MemLedger) {
        let mailboxes = FileMailboxes::at(&setup.config.path().join("reports"));
        let at = |s| humantime::parse_rfc3339(s).unwrap();
        let mut members = vec![];
        let mut herdr = herdr();
        for name in names {
            let pane_id = format!("w1:p{name}");
            mailboxes
                .append(
                    name,
                    &crate::report::Entry::new(
                        at("2026-12-14T10:00:00Z"),
                        crate::report::Body::Start { resumed: false },
                    ),
                )
                .unwrap();
            mailboxes
                .append(
                    name,
                    &crate::report::Entry::new(
                        at("2026-12-14T11:00:00Z"),
                        crate::report::Body::Done {
                            text: "PR open".into(),
                        },
                    ),
                )
                .unwrap();
            herdr = herdr.with_raw_agent(crate::herdr::Agent {
                name: Some(name.to_string()),
                pane_id: pane_id.clone(),
                tab_id: format!("w1:t{name}"),
                status: crate::herdr::AgentStatus::Idle,
                session_id: None,
                launch_pending: false,
                cwd: None,
                title: None,
                display_agent: None,
            });
            members.push(AgentRecord {
                pane_id,
                template: Some("pr".into()),
                params: Some(BTreeMap::from([(
                    "number".to_string(),
                    name.trim_start_matches("zpr-").to_string(),
                )])),
                ..member(name, Some("prs"), false)
            });
        }
        (herdr, ledger(&members))
    }

    /// Like `feed`, but as the lead `lead-prs` of herd `prs`, whose spawns go
    /// through the lead's guard. The guard reads the lead's kept record.
    fn feed_as_lead(setup: &Setup, herdr: &FakeHerdr, ledger: &mut MemLedger) -> Result<Fed> {
        let kept = setup.paths().config_dir().join("sandbox");
        fs::create_dir_all(&kept).unwrap();
        fs::write(
            kept.join("lead-prs.lead.json"),
            r#"{"herd": "prs", "args": []}"#,
        )
        .unwrap();
        let req = FeedRequest {
            lead: Some(ForLead {
                name: "lead-prs".into(),
                herd: "prs".into(),
                elsewhere: false,
            }),
            ..setup.request(false, None)
        };
        feed(herdr, ledger, &setup.paths(), &req, Some("w1"))
    }

    #[test]
    fn max_waiting_holds_spawns_while_that_many_members_wait_on_the_lead() {
        let setup = Setup::new("printf '7\\n8\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 1\n";
        fs::write(&herd, text).unwrap();
        let (herdr, ledger) = waiting_on_lead(&setup, &["zpr-1"]);
        let mut ledger = with_lead(ledger, "prs");

        let fed = feed_as_lead(&setup, &herdr, &mut ledger).unwrap();

        assert!(
            fed.lines
                .contains(&"held spawns: waiting on lead: 1, max_waiting: 1".to_string()),
            "{:?}",
            fed.lines
        );
        assert!(!ledger.entries().unwrap().contains_key("zpr-7"));
    }

    #[test]
    fn a_held_feed_still_reports_a_malformed_line_and_exits_4() {
        let setup = Setup::new("printf '7 8\\n9\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 1\n";
        fs::write(&herd, text).unwrap();
        let (herdr, mut ledger) = waiting_on_lead(&setup, &["zpr-1"]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "held spawns: waiting on lead: 1, max_waiting: 1",
                "error: 7 8: template pr takes 1 param (number), got 2",
                "prs: 0 retired, 0 added, 0 skipped, 1 error",
            ]
        );
        assert_eq!(fed.code, LINE_ERRORS_EXIT);
        assert!(!ledger.entries().unwrap().contains_key("zpr-9"));
    }

    #[test]
    fn max_waiting_holds_spawns_while_herdrs_agent_list_cant_be_read() {
        let setup = Setup::new("printf '7\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 2\n";
        fs::write(&herd, text).unwrap();
        let herdr = herdr();
        herdr.set_malformed(true);
        let mut ledger = MemLedger::default();

        for dry_run in [true, false] {
            let fed = setup.feed(&herdr, &mut ledger, dry_run).unwrap();

            assert!(
                fed.lines[0].starts_with("error: herdr's `agent list` output is malformed"),
                "{:?}",
                fed.lines
            );
            assert_eq!(
                fed.lines[1],
                "held spawns: waiting on lead: unknown, herdr's agent list is unreadable, \
                 max_waiting: 2",
            );
            assert!(
                !fed.lines.iter().any(|l| l.contains("add zpr-7")),
                "{:?}",
                fed.lines
            );
            assert_eq!(fed.code, 0);
        }
        assert!(!ledger.entries().unwrap().contains_key("zpr-7"));
    }

    #[test]
    fn max_waiting_fills_free_slots_again_while_fewer_members_wait() {
        let setup = Setup::new("printf '7\\n8\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 2\n";
        fs::write(&herd, text).unwrap();
        let (herdr, mut ledger) = waiting_on_lead(&setup, &["zpr-1"]);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-7",
                "added zpr-8",
                "prs: 0 retired, 2 added, 0 skipped, 0 errors"
            ],
        );
    }

    #[test]
    fn max_waiting_counts_an_unknown_member_as_not_waiting() {
        let setup = Setup::new("printf '7\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 1\n";
        fs::write(&herd, text).unwrap();
        let (herdr, mut ledger) = waiting_on_lead(&setup, &["zpr-1"]);
        herdr.set_status("zpr-1", crate::herdr::AgentStatus::Unknown);

        let fed = setup.feed(&herdr, &mut ledger, false).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-7",
                "prs: 0 retired, 1 added, 0 skipped, 0 errors"
            ],
        );
    }

    #[test]
    fn a_dry_run_says_it_holds_spawns_and_how_many_wait() {
        let setup = Setup::new("printf '7\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 1\n";
        fs::write(&herd, text).unwrap();
        let (herdr, mut ledger) = waiting_on_lead(&setup, &["zpr-1"]);

        let fed = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert!(
            fed.lines
                .contains(&"held spawns: waiting on lead: 1, max_waiting: 1".to_string()),
            "{:?}",
            fed.lines
        );
        assert!(!fed.lines.iter().any(|l| l.starts_with("would add")));
    }

    #[test]
    fn max_waiting_counts_a_led_herds_members_the_same_as_an_unled_herds() {
        let setup = Setup::new("printf '7\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 1\n";
        fs::write(&herd, text).unwrap();
        let (herdr, mut ledger) = waiting_on_lead(&setup, &["zpr-1"]);
        ledger.0.insert(
            "lead-prs".into(),
            AgentRecord {
                role: Some(crate::ledger::Role::Lead),
                ..member("lead-prs", Some("prs"), false)
            },
        );

        let fed = feed_as_lead(&setup, &herdr, &mut ledger).unwrap();

        assert!(
            fed.lines
                .contains(&"held spawns: waiting on lead: 1, max_waiting: 1".to_string()),
            "{:?}",
            fed.lines
        );
    }

    #[test]
    fn max_waiting_fills_free_slots_again_for_a_led_herd_through_the_leads_guard() {
        let setup = Setup::new("printf '7\\n8\\n'", 3);
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 2\n";
        fs::write(&herd, text).unwrap();
        let (herdr, ledger) = waiting_on_lead(&setup, &["zpr-1"]);
        let mut ledger = with_lead(ledger, "prs");

        let fed = feed_as_lead(&setup, &herdr, &mut ledger).unwrap();

        assert_eq!(
            fed.lines,
            [
                "added zpr-7",
                "added zpr-8",
                "prs: 0 retired, 2 added, 0 skipped, 0 errors"
            ],
        );
    }

    #[test]
    fn a_dry_run_does_not_count_a_member_it_would_retire_as_waiting() {
        let setup = Setup::with_done("printf '7\\n'", 3, "test -f done-{number}");
        let herd = setup.config.path().join("herds/prs.toml");
        let text = fs::read_to_string(&herd).unwrap() + "max_waiting = 1\n";
        fs::write(&herd, text).unwrap();
        setup.touch("done-1");
        let (herdr, mut ledger) = waiting_on_lead(&setup, &["zpr-1"]);

        let dry = setup.feed(&herdr, &mut ledger, true).unwrap();

        assert!(
            dry.lines.iter().any(|l| l.starts_with("would add zpr-7")),
            "{:?}",
            dry.lines
        );
        assert!(!dry.lines.iter().any(|l| l.starts_with("held spawns")));
        let real = setup.feed(&herdr, &mut ledger, false).unwrap();
        assert!(
            real.lines.iter().any(|l| l == "added zpr-7"),
            "{:?}",
            real.lines
        );
    }
}

/// Runs on every OS, Windows's CI included.
#[cfg(test)]
mod clone_tests {
    use crate::report::FileMailboxes;
    use std::fs;
    use std::time::Duration;

    use super::*;

    /// A feed that has nothing for other hosts.
    fn feed(
        herdr: &dyn Herdr,
        ledger: &mut dyn Ledger,
        paths: &Paths,
        req: &FeedRequest,
        inherited_workspace: Option<&str>,
    ) -> Result<Fed> {
        let unsent = &mut Unsent::default();
        let fed = super::feed(herdr, ledger, paths, req, inherited_workspace, unsent)?;
        assert!(unsent.queue.is_empty(), "{unsent:?}");
        Ok(fed)
    }
    use crate::herd::Paths;
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::MemLedger;
    use crate::process::FakeProcs;

    #[test]
    fn feed_spawns_a_member_in_its_own_clone_and_its_done_check_retires_it_removing_the_clone() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let config = tempfile::tempdir().unwrap();
        fs::create_dir(config.path().join("herds")).unwrap();
        let herd = format!(
            "repo = {:?}\n[template.pr]\nparams = [\"number\"]\nname = \"zpr-{{number}}\"\n\
             branch = \"feat/{{number}}\"\nprompt = \"review {{number}}\"\n\
             done = \"test -f done-{{number}}\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"cat tasks\"\nmax = 1\n",
            repo.display().to_string(),
        );
        fs::write(config.path().join("herds/prs.toml"), herd).unwrap();
        fs::write(repo.join("tasks"), "7\n").unwrap();
        let owner = Process { pid: 7, start: 70 };
        let mut procs = FakeProcs::default();
        procs.add(owner.pid, "loopherd", 1, owner.start);
        let req = FeedRequest {
            shepherd: &crate::authority::MemShepherd::default(),
            herd: "prs".into(),
            dry_run: false,
            ready_timeout: Duration::from_secs(60),
            command_timeout: Duration::from_secs(10),
            own_pane: None,
            own_lineage: vec![],
            own_socket: None,
            mailboxes: &FileMailboxes::at(&config.path().join("reports")),
            claude_dir: None,
            after_merge_timeout: Duration::from_secs(5),
            after_merge_wait: Duration::from_secs(5),
            owner,
            procs: &procs,
            paused: &crate::authority::MemPaused::default(),
            locks: &crate::authority::MemLocks::default(),
            lead: None,
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            lfs: &crate::lfs_lock::GitLfs,
            requester: None,
            elsewhere: None,
            reserve: None,
        };
        let paths = Paths::under(config.path());
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = MemLedger::default();
        let clone = crate::worktree::worktree_path(&repo, "feat/7");

        let spawned = feed(&herdr, &mut ledger, &paths, &req, Some("w1")).unwrap();

        assert!(
            spawned
                .lines
                .iter()
                .any(|l| l.ends_with("1 added, 0 skipped, 0 errors")),
            "{:?}",
            spawned.lines
        );
        assert!(clone.join(".git").is_dir(), "{:?}", spawned.lines);

        fs::write(repo.join("done-7"), "").unwrap();
        let retired = feed(&herdr, &mut ledger, &paths, &req, Some("w1")).unwrap();

        assert!(
            retired.lines[0].ends_with(&format!("; removed {}", clone.display())),
            "{:?}",
            retired.lines
        );
        assert!(!clone.exists());
        assert!(ledger.entries().unwrap()["zpr-7"].retired);
    }
}
