//! `loopherd status`: ledger members grouped by herd with herdr's live status.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};

use crate::away::HerdsAway;
use crate::feed::{claimable, run_in_repo, run_source};
use crate::herd::{self, Paths};
use crate::herd_view::{
    Herd, HostWait, LeadWait, Member, Options, Question, QueueTasks, Tasks, View, Waiting,
    lead_wait, view,
};
use crate::herdr::{AgentStatus, Herdr, MalformedReply};
use crate::ledger::{AgentRecord, Ledger};
use crate::pause;
use crate::report::{Kind, Mailboxes};
use crate::sharing::{Kinds, Tag};
use crate::shepherds::Shepherds;
use crate::stall;
pub use crate::subagents::Subagents;
use crate::watch::{LeadWatches, line, printable};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `color` greys gone members.
    Text {
        color: bool,
    },
    Json,
}

#[derive(Debug)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// One read of herdr and the ledger, shared by `status` and the TUI.
#[derive(Debug)]
pub struct Read {
    pub view: View,
    /// The ledger's entries `view` was made from.
    pub entries: BTreeMap<String, AgentRecord>,
    /// Why every status is unknown, when it is, and pauses that couldn't be read; one per line.
    pub problem: Option<String>,
    /// 2 when herdr is unreachable, 3 when its `agent list` reply is malformed.
    pub code: i32,
}

/// Reads herdr once and the ledger once; changes neither. When herdr's agents
/// can't be read it still returns the ledger, every status unknown.
pub fn read(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    pauses: &pause::Pauses,
    options: Options,
    subagents: Option<&Subagents>,
    shepherds: Option<&Shepherds>,
) -> Result<Read> {
    let mailboxes = subagents.map(|s| (s, true));
    let mut read = read_with(
        herdr,
        ledger,
        Some(pauses),
        options,
        None,
        true,
        mailboxes,
        shepherds,
    )?;
    mark_trust_dialogs(&mut read.view, herdr);
    if let Some(mailboxes) = subagents {
        mark_waits(&mut read.view, mailboxes);
    }
    Ok(read)
}

/// [`read`] without each member's branch, which costs a git call per member,
/// or the herds' pauses.
pub fn read_statuses(herdr: &dyn Herdr, ledger: &dyn Ledger, options: Options) -> Result<Read> {
    read_with(herdr, ledger, None, options, None, false, None, None)
}

/// `mailboxes` marks members in review, and with `true` lists their subagents.
#[allow(clippy::too_many_arguments)]
fn read_with(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    pauses: Option<&pause::Pauses>,
    options: Options,
    only: Option<&str>,
    branches: bool,
    mailboxes: Option<(&Subagents, bool)>,
    shepherds: Option<&Shepherds>,
) -> Result<Read> {
    let mut entries = ledger.entries()?;
    if let Some(herd) = only {
        entries.retain(|_, r| r.herd.as_deref() == Some(herd));
    }
    let (agents, malformed, problem, code) = match herdr.agents() {
        Ok(mut agents) => {
            crate::matching::follow_continued(herdr, &mut agents, entries.values());
            crate::herd_view::drop_agents_of(&mut agents, &ledger.left_out()?, ledger.host());
            (Some(agents), false, None, 0)
        }
        Err(e) if e.downcast_ref::<MalformedReply>().is_some() => (
            None,
            true,
            Some(format!(
                "error: herdr's `agent list` output is malformed, every status is unknown: {e:#}"
            )),
            3,
        ),
        Err(e) => (
            None,
            false,
            Some(format!(
                "warning: herdr unreachable, every status is unknown: {e:#}"
            )),
            2,
        ),
    };
    let pinned = Branches::default();
    let branch = |record: &AgentRecord| branches.then(|| pinned.of(record)).flatten();
    // Listed whether shown or not, so a shepherd among them can be told and left out.
    let listing = Options {
        strays: true,
        ..options
    };
    let mut view = view(&entries, agents.as_deref(), ledger.host(), listing, branch);
    if let Some(shepherds) = shepherds {
        view.show_shepherds(shepherds.read(herdr, agents.as_deref()));
    }
    view.strays.agents = view.strays.agents.filter(|_| options.strays);
    view.herdr_reachable = agents.is_some() || malformed;
    if let Some((mailboxes, list_subagents)) = mailboxes {
        if list_subagents {
            crate::subagents::fill(&mut view, &entries, mailboxes);
        }
        mark_reviews(&mut view, &entries, mailboxes.mailboxes);
    }
    let mut problems: Vec<String> = problem.into_iter().collect();
    problems.extend(pinned.into_refusals());
    if let Some(pauses) = pauses {
        let in_ledger = entries.values().filter_map(|e| e.herd.clone());
        let (mut readings, warning) = pauses.of(in_ledger);
        if let Some(herd) = only {
            readings.retain(|(name, _)| name == herd);
        }
        problems.extend(warning);
        problems.extend(add_pauses(&mut view.herds, readings));
    }
    Ok(Read {
        view,
        entries,
        problem: (!problems.is_empty()).then(|| problems.join("\n")),
        code,
    })
}

/// Marks each paused herd, adding one the view left out for having no
/// active members; returns a warning per pause it couldn't read.
fn add_pauses(herds: &mut Vec<Herd>, pauses: Vec<(String, pause::Reading)>) -> Vec<String> {
    let mut warnings = vec![];
    for (name, reading) in pauses {
        let Some(pause) = reading.pause() else {
            continue;
        };
        warnings.extend(reading.warning(&name));
        match herds.binary_search_by(|h| h.name.as_str().cmp(&name)) {
            Ok(i) => herds[i].paused = Some(pause),
            Err(i) => herds.insert(
                i,
                Herd {
                    name,
                    paused: Some(pause),
                    members: vec![],
                    slots: 0,
                    lead_wait: None,
                    tasks: QueueTasks::default(),
                    waiting: vec![],
                    stale_since: None,
                    sharing: None,
                },
            ),
        }
    }
    warnings
}

/// `error` on one line, naming the command by `key`: its first line and, when
/// it has more, its last, which is where a tool's own error usually is.
fn reason(key: &str, command: &str, error: &anyhow::Error) -> String {
    let error = format!("{error:#}");
    let error = match error.strip_prefix(&format!("{command:?} ")) {
        Some(rest) => format!("{key} {rest}"),
        None => format!("{key}: {error}"),
    };
    let mut lines = error.trim().lines();
    let first = lines.next().unwrap_or_default();
    match lines.last() {
        Some(last) => printable(&format!("{first} … {last}")),
        None => printable(first),
    }
}

/// Where `status` finds herd files, and how long each queue command may run.
pub struct Queues<'a> {
    pub paths: &'a Paths,
    pub timeout: Duration,
}

/// Counts the tasks of each herd whose queue has a `backlog`, adding a herd
/// the view left out. One whose repo is a member's clone runs neither command
/// there and shows that as why (D445). Herd files that can't be read or listed are left to
/// `herds` and the pause warning.
fn add_tasks(herds: &mut Vec<Herd>, queues: &Queues, ledger: &dyn Ledger, only: Option<&str>) {
    let Ok(names) = queues.paths.definitions.names() else {
        return;
    };
    for name in names.into_iter().filter(|n| only.is_none_or(|h| h == n)) {
        let Ok(queue) = herd::queue(queues.paths, &name) else {
            continue;
        };
        let Some(backlog) = &queue.backlog else {
            continue;
        };
        let tasks = match crate::spawn::refuse_clone_as_herd_repo(ledger, &queue.repo) {
            Ok(()) => {
                let claimable = run_source(&queue, queues.timeout).and_then(|(tasks, _)| {
                    claimable(ledger, queues.paths, &queue, &name, &[], &tasks).map(|c| c.count)
                });
                let unready = run_in_repo(backlog, &queue.repo, queues.timeout)
                    .map(|(tasks, _)| tasks.lines().filter(|l| !l.trim().is_empty()).count());
                Tasks {
                    claimable: claimable.map_err(|e| reason("source", &queue.source, &e)),
                    unready: unready.map_err(|e| reason("backlog", backlog, &e)),
                }
            }
            Err(e) => {
                let why = printable(&format!("repo: {e:#}"));
                Tasks {
                    claimable: Err(why.clone()),
                    unready: Err(why),
                }
            }
        };
        let tasks = QueueTasks(Some(tasks));
        match herds.binary_search_by(|h| h.name.as_str().cmp(&name)) {
            Ok(i) => herds[i].tasks = tasks,
            Err(i) => herds.insert(
                i,
                Herd {
                    name,
                    paused: None,
                    members: vec![],
                    slots: 0,
                    lead_wait: None,
                    tasks,
                    waiting: vec![],
                    stale_since: None,
                    sharing: None,
                },
            ),
        }
    }
}

/// Prints [`read`]'s view, with each backlog herd's task counts when given
/// `queues`, exiting 2 if herdr is unreachable and 3 if its `agent list`
/// reply is malformed. The mailboxes in `subagents` mark stalled members,
/// and list running subagents in the JSON.
/// Each of `shepherds` is listed above the herds.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn status(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    pauses: &pause::Pauses,
    queues: Option<&Queues>,
    options: Options,
    format: Format,
    subagents: Option<&Subagents>,
    lead_watches: &dyn LeadWatches,
    away: &HerdsAway,
    shepherds: Option<&Shepherds>,
) -> Result<Output> {
    let shown = shown(
        herdr,
        ledger,
        pauses,
        queues,
        options,
        format,
        None,
        subagents,
        lead_watches,
        away,
        shepherds,
    )?;
    shown.output(format, None)
}

/// [`status`] as a lead sees it: herd `herd` alone, with its retired members
/// for `all`, and no shepherds or strays, which belong to no herd. `kinds`
/// tells its tag.
#[allow(clippy::too_many_arguments)]
pub fn herd_status(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    pauses: &pause::Pauses,
    queues: Option<&Queues>,
    all: bool,
    format: Format,
    herd: &str,
    subagents: Option<&Subagents>,
    lead_watches: &dyn LeadWatches,
    away: &HerdsAway,
    kinds: Option<&Kinds>,
) -> Result<Output> {
    let options = Options { all, strays: false };
    let mut shown = shown(
        herdr,
        ledger,
        pauses,
        queues,
        options,
        format,
        Some(herd),
        subagents,
        lead_watches,
        away,
        None,
    )?;
    shown.tag_by(kinds);
    shown.output(format, Some(herd))
}

/// What `status` shows, before it is printed, so two machines' herds can be shown as one.
#[derive(Debug)]
pub struct Shown {
    pub view: View,
    pub problem: Option<String>,
    pub code: i32,
}

impl Shown {
    /// Adds the herds and members of `more`, read from other stores of this
    /// machine, keeping the shepherds and strays this read found.
    pub fn merge(&mut self, more: Shown) {
        let (view, more) = (&mut self.view, more.view);
        view.herds.extend(more.herds);
        view.herds.sort_by(|a, b| a.name.cmp(&b.name));
        view.ungrouped.extend(more.ungrouped);
        if let Some(retired) = more.retired {
            view.retired.get_or_insert_default().extend(retired);
        }
    }

    /// Tags each herd with the kind `of` tells.
    pub fn tag(&mut self, of: &dyn Fn(&str) -> Option<Tag>) {
        for herd in &mut self.view.herds {
            herd.sharing = of(&herd.name);
        }
    }

    /// Tags each herd with its kind, warning of those that can't be told.
    pub fn tag_by(&mut self, kinds: Option<&Kinds>) {
        if let Some(kinds) = kinds {
            self.tag(&|herd| kinds.of(herd));
            self.warn(kinds.problem());
        }
    }

    /// Adds `problem` to what is told beside the listing.
    pub fn warn(&mut self, problem: Option<String>) {
        let told: Vec<String> = self.problem.take().into_iter().chain(problem).collect();
        self.problem = (!told.is_empty()).then(|| told.join("\n"));
    }

    pub fn output(self, format: Format, only: Option<&str>) -> Result<Output> {
        let Shown {
            view,
            problem,
            code,
        } = self;
        let stdout = match (format, only) {
            (Format::Text { color }, _) => text(&view, color, only.is_none()),
            (Format::Json, None) => serde_json::to_string_pretty(&view)? + "\n",
            (Format::Json, Some(_)) => {
                let mut json = serde_json::to_value(&view)?;
                if let Some(fields) = json.as_object_mut() {
                    fields.remove("strays");
                    fields.remove("shepherds");
                }
                serde_json::to_string_pretty(&json)? + "\n"
            }
        };
        Ok(Output {
            stdout,
            stderr: problem.map(|p| p + "\n").unwrap_or_default(),
            code,
        })
    }
}

/// [`status`], or with `only` [`herd_status`], before it is printed.
#[allow(clippy::too_many_arguments)]
pub fn shown(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    pauses: &pause::Pauses,
    queues: Option<&Queues>,
    options: Options,
    format: Format,
    only: Option<&str>,
    subagents: Option<&Subagents>,
    lead_watches: &dyn LeadWatches,
    away: &HerdsAway,
    shepherds: Option<&Shepherds>,
) -> Result<Shown> {
    let mailboxes = subagents.map(|s| (s, format == Format::Json));
    let Read {
        mut view,
        mut problem,
        code,
        ..
    } = read_with(
        herdr,
        ledger,
        Some(pauses),
        options,
        only,
        true,
        mailboxes,
        shepherds,
    )?;
    mark_trust_dialogs(&mut view, herdr);
    mark_away(&mut view, away);
    let lines: Vec<String> = problem
        .into_iter()
        .chain(away.warnings().iter().cloned())
        .collect();
    problem = (!lines.is_empty()).then(|| lines.join("\n"));
    if let Some(mailboxes) = subagents {
        let watching = |lead: &str| lead_watches.may_run(lead);
        let fallbacks = mark_stalls(&mut view, mailboxes, queues.map(|q| q.paths), &watching);
        let waits = mark_lead_waits(&mut view, queues.map(|q| q.paths), mailboxes.now);
        let lines = problem
            .into_iter()
            .chain(fallbacks)
            .chain(waits)
            .collect::<Vec<_>>();
        problem = (!lines.is_empty()).then(|| lines.join("\n"));
        mark_waits(&mut view, mailboxes);
    }
    if let Some(queues) = queues {
        add_tasks(&mut view.herds, queues, ledger, only);
    }
    Ok(Shown {
        view,
        problem,
        code,
    })
}

/// `herd`'s members waiting on its lead, read as `status` reads them, but not
/// `leaving`, the members a dry run would retire; `None` when herdr's agent
/// list can't be read. Also returns the herdr problem, if any.
pub fn lead_wait_of(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    mailboxes: &dyn Mailboxes,
    now: SystemTime,
    herd: &str,
    leaving: &[String],
    max_waiting: usize,
) -> Result<(Option<LeadWait>, Option<String>)> {
    let subagents = Subagents { mailboxes, now };
    let read = read_with(
        herdr,
        ledger,
        None,
        Options::default(),
        Some(herd),
        false,
        Some((&subagents, false)),
        None,
    )?;
    if read.code != 0 {
        return Ok((None, read.problem));
    }
    let members: Vec<Member> = read
        .view
        .herds
        .iter()
        .find(|h| h.name == herd)
        .map(|h| {
            h.members
                .iter()
                .filter(|m| !leaving.contains(&m.name))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Ok((
        Some(lead_wait(&members, Some(max_waiting), now)),
        read.problem,
    ))
}

/// Fills each herd's members waiting on its lead, and whether they saturate it.
/// Returns why each herd whose file can't be read falls back to no `max_waiting`.
pub fn mark_lead_waits(view: &mut View, paths: Option<&Paths>, now: SystemTime) -> Vec<String> {
    let mut problems = vec![];
    for herd in &mut view.herds {
        let (max_waiting, problem) =
            paths.map_or((None, None), |paths| herd::max_waiting(paths, &herd.name));
        problems.extend(problem);
        herd.lead_wait = Some(lead_wait(&herd.members, max_waiting, now));
    }
    problems
}

/// Marks each open herd member parked on a paused stop for at least its
/// herd's `stalled_after`; the default without `paths`. Returns why each herd
/// that has a file fell back to the default.
/// `watching` says whether a lead's watch runs; it is asked only past the threshold.
fn mark_stalls(
    view: &mut View,
    mailboxes: &Subagents,
    paths: Option<&Paths>,
    watching: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut problems = vec![];
    for herd in &mut view.herds {
        let (after, problem) = paths.map_or((stall::DEFAULT_AFTER, None), |paths| {
            herd::stalled_after(paths, &herd.name)
        });
        problems.extend(problem);
        for member in herd
            .members
            .iter_mut()
            .filter(|m| !m.gone && !m.attended && m.retired.is_none())
        {
            let dir = mailboxes.mailboxes;
            let Ok(parked) = stall::parked(dir, &member.name, member.status, None, mailboxes.now)
            else {
                continue;
            };
            let parked = parked.filter(|_| {
                paths.is_none_or(|paths| !crate::lock_wait::parked(paths, &herd.name, &member.name))
            });
            let stalled = stall::stalled(parked, after, member.lead, || watching(&member.name));
            member.stalled = stalled.map(|p| p.minutes());
        }
    }
    problems
}

/// The status of a member blocked at Claude's dialog asking to trust its folder.
pub const TRUST_DIALOG: &str = "stopped at trust dialog";
const SESSION_MISMATCH: &str = "session mismatch";
pub const GONE_LEGEND: &str = "gone: no live agent matches it; `loopherd revive` can bring it back";
pub const SESSION_MISMATCH_LEGEND: &str =
    "session mismatch: ledger session isn't herdr's; run `loopherd doctor`";

/// Marks each blocked member whose pane shows Claude's trust dialog; only a
/// blocked member's pane is read.
fn mark_trust_dialogs(view: &mut View, herdr: &dyn Herdr) {
    let groups = view.herds.iter_mut().map(|h| &mut h.members);
    for member in groups.chain([&mut view.ungrouped]).flatten() {
        member.trust_dialog = member.status == AgentStatus::Blocked
            && !member.gone
            && member.retired.is_none()
            && herdr
                .visible_text(&member.pane)
                .is_ok_and(|screen| crate::trust::dialog_showing(&screen));
    }
}

/// Marks each open worker in review and sorts it where a done one goes.
/// Leads and slotless members wait on no review, so they keep herdr's status.
fn mark_reviews(
    view: &mut View,
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
) {
    let groups = view.herds.iter_mut().map(|h| &mut h.members);
    for members in groups.chain([&mut view.ungrouped]) {
        mark_reviews_in(members, entries, mailboxes);
        crate::herd_view::sort(members);
    }
}

/// Sets each member's `in_review` and `done_at` from its latest `done` report.
pub fn mark_reviews_in(
    members: &mut [Member],
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
) {
    for member in members.iter_mut() {
        let record = entries.get(&member.name).filter(|r| herd::holds_slot(r));
        let stopped = matches!(member.status, AgentStatus::Idle | AgentStatus::Done);
        let done = record
            .filter(|_| stopped && !member.gone)
            .and_then(|r| crate::report::done_since_start(mailboxes, &member.name, &r.created));
        member.in_review = done.is_some();
        member.done_at = done.and_then(|at| humantime::parse_rfc3339_weak(&at).ok());
    }
}

/// Marks each herd stale when `away` was read offline, each member whose
/// host it holds disconnected, and lists under its herd each step waiting
/// for one, and the herds other devices host.
fn mark_away(view: &mut View, away: &HerdsAway) {
    view.hosted_elsewhere = away.hosted_elsewhere().to_vec();
    for herd in &mut view.herds {
        herd.stale_since = away.stale_since().map(str::to_string);
        let Some(away) = away.herd(&herd.name) else {
            continue;
        };
        for member in &mut herd.members {
            let Some(host) = &member.host else {
                continue;
            };
            let Some(since) = away.disconnected_since(host) else {
                continue;
            };
            member.unreachable_since = Some(since.to_string());
            member.host_out_of_date = away.out_of_date(host);
            if let Some(wait) = away.waiting(&member.name).filter(|w| w.host == *host) {
                herd.waiting.push(HostWait {
                    member: member.name.clone(),
                    step: wait.step.clone(),
                    host: host.clone(),
                    since: since.to_string(),
                });
            }
        }
    }
}

/// Marks each open member waiting on a question, or lead on a gate request,
/// with its age, and sorts those it blocks where blocked ones go.
fn mark_waits(view: &mut View, mailboxes: &Subagents) {
    let store = mailboxes.mailboxes;
    let groups = view.herds.iter_mut().map(|h| &mut h.members);
    for members in groups.chain([&mut view.ungrouped]) {
        let lead = members.iter().find(|m| m.lead).map(|m| m.name.clone());
        for member in members.iter_mut().filter(|m| !m.gone) {
            let elsewhere = member.host.is_some() || !store.holds_marks();
            let wait = match elsewhere {
                true => crate::awaiting::wait_elsewhere(store, &member.name, member.lead),
                false => crate::awaiting::wait(store, &member.name, member.lead),
            };
            let wait = wait.filter(|w| member.lead || w.kind == Kind::Question);
            member.waiting = wait.map(|wait| {
                let age = mailboxes.now.duration_since(wait.since).unwrap_or_default();
                let waits_for = lead.clone().filter(|_| !member.lead);
                Waiting {
                    kind: wait.kind,
                    minutes: age.as_secs() / 60,
                    question: (wait.kind == Kind::Question).then(|| Question {
                        text: wait.text,
                        asked: wait.at,
                        more: wait.more,
                        waits_for: waits_for.unwrap_or_else(|| "you or the shepherd".into()),
                    }),
                }
            });
        }
        crate::herd_view::sort(members);
    }
}

/// Members' branches, and why any are unknown: one line per member whose
/// checkout's HEAD can't be read or names no branch or commit.
#[derive(Default)]
pub(crate) struct Branches {
    refusals: RefCell<Vec<String>>,
}

impl Branches {
    /// The worktree's checked-out branch, `detached`, or `None` when there's no
    /// worktree or it can't be read. The repo's own branch says nothing about the agent's.
    /// The worktree may be a member's to write, and git blocks on a HEAD made a
    /// FIFO, so its HEAD is read from the file, never by git in the worktree.
    pub(crate) fn of(&self, record: &AgentRecord) -> Option<String> {
        let dir = record.worktree.as_deref().filter(|d| d.is_dir())?;
        crate::worktree::git_dir(dir)
            .and_then(|git_dir| branch_in(&git_dir))
            .inspect_err(|e| {
                self.refusals.borrow_mut().push(format!(
                    "warning: {}'s branch is unknown: {e:#}",
                    record.name
                ))
            })
            .ok()
    }

    pub(crate) fn into_refusals(self) -> Vec<String> {
        self.refusals.into_inner()
    }
}

/// The branch the `HEAD` of `git_dir` names, or `detached` for a commit,
/// opened only when it is a plain file.
fn branch_in(git_dir: &Path) -> Result<String> {
    let head = git_dir.join("HEAD");
    let mut text = String::new();
    let file = crate::report::plain_file_to_read(&head)
        .with_context(|| format!("open {}", head.display()))?;
    std::io::Read::read_to_string(&mut std::io::Read::take(file, 1 << 10), &mut text)
        .with_context(|| format!("read {}", head.display()))?;
    let text = text.trim();
    let target = if text == REFTABLE_HEAD {
        crate::reftable::head(git_dir)?
    } else if matches!(text.len(), 40 | 64) && text.chars().all(|c| c.is_ascii_hexdigit()) {
        None
    } else {
        let named = text.strip_prefix("ref:").unwrap_or_default();
        Some(named.trim_start().to_string())
    };
    let Some(target) = target else {
        return Ok("detached".into());
    };
    match target.strip_prefix("refs/heads/") {
        Some(branch) if is_branch_name(branch) => Ok(branch.to_string()),
        _ => bail!("{} names no branch or commit", head.display()),
    }
}

/// What git writes to the `HEAD` file of a reftable checkout, whose real
/// `HEAD` is in its tables.
const REFTABLE_HEAD: &str = "ref: refs/heads/.invalid";

/// Whether git would take `name` as a branch name: no part empty, leading
/// with `.` or ending `.lock`, and none of the characters git refuses.
fn is_branch_name(name: &str) -> bool {
    name != "@"
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .chars()
            .any(|c| c.is_control() || " ~^:?*[\\".contains(c))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// Member sections in display order, each with its header.
pub fn sections(view: &View) -> Vec<(String, &[Member])> {
    // Only --all shows a herd with no active members; its entries are under `retired`.
    let mut sections: Vec<(String, &[Member])> = view
        .herds
        .iter()
        .map(|h| {
            let mut header = h.name.clone();
            if let Some(tag) = &h.sharing {
                header += &format!("  {}", tag.text());
            }
            if h.members.is_empty() && h.paused.is_none() && h.tasks.0.is_none() {
                header += " (retired only)";
            }
            if let Some(since) = &h.stale_since {
                header += &format!("  {}", crate::away::stale_text(since));
            }
            if let Some(pause) = &h.paused {
                header += &format!("  {pause}");
            }
            if let Some(tasks) = &h.tasks.0 {
                header += &format!("  {tasks}");
            }
            if let Some(wait) = h.lead_wait.filter(|w| w.waiting > 0) {
                header += &format!("  {}", wait.text());
                if wait.saturated {
                    header += &format!("  {}", line::SATURATED);
                }
            }
            (header, h.members.as_slice())
        })
        .collect();
    if !view.ungrouped.is_empty() {
        sections.push(("ungrouped".into(), &view.ungrouped));
    }
    if let Some(retired) = &view.retired {
        sections.push(("retired".into(), retired));
    }
    sections
}

fn text(view: &View, color: bool, strays: bool) -> String {
    let sections = sections(view);
    let rows: Vec<Vec<Vec<String>>> = sections
        .iter()
        .map(|(_, members)| members.iter().map(row).collect())
        .collect();
    let members_and_rows = || {
        sections
            .iter()
            .zip(&rows)
            .flat_map(|((_, members), rows)| members.iter().zip(rows))
    };
    // A retired row's long status cell widens only retired rows, not live ones.
    let open_widths = widths(
        members_and_rows()
            .filter(|(m, _)| m.retired.is_none())
            .map(|(_, row)| row),
    );
    let all_widths = widths(rows.iter().flatten());
    // Sections start with the herds', in order; ungrouped and retired have no waits.
    let mut waits = view.herds.iter().map(|h| h.waiting.as_slice());
    let mut out = crate::shepherds::text(&view.shepherds);
    for ((name, members), rows) in sections.iter().zip(&rows) {
        out += &format!("{name}\n");
        for (member, row) in members.iter().zip(rows) {
            let widths = match member.retired {
                Some(_) => &all_widths,
                None => &open_widths,
            };
            let line = aligned(row, widths);
            out += &match color && member.gone {
                true => format!("  \x1b[2m{line}\x1b[0m\n"),
                false => format!("  {line}\n"),
            };
        }
        for wait in waits.next().unwrap_or_default() {
            out += &format!("  {}\n", wait.text());
        }
    }
    for hosted in &view.hosted_elsewhere {
        out += &format!("{}\n", hosted.text());
    }
    if strays {
        out += &stray_lines(view);
    }
    let shown = || sections.iter().flat_map(|(_, m)| m.iter());
    if shown().any(|m| m.gone) {
        out += &format!("{GONE_LEGEND}\n");
    }
    if shown().any(|m| m.session_mismatch) {
        out += &format!("{SESSION_MISMATCH_LEGEND}\n");
    }
    out
}

/// A member's status: a retired entry's names its retirement so a grepped row
/// can't pass for an open member, whatever herdr says of its pane.
pub fn label(member: &Member) -> String {
    label_aged(member, true)
}

/// [`label`] without the minutes a stall or wait has lasted, which change
/// while the status itself holds.
pub fn ageless_label(member: &Member) -> String {
    label_aged(member, false)
}

fn label_aged(member: &Member, aged: bool) -> String {
    let age = |minutes: u64| match aged {
        true => format!(" {minutes}m"),
        false => String::new(),
    };
    let mismatch = |status: String| match member.session_mismatch {
        true => format!("{status}, {SESSION_MISMATCH}"),
        false => status,
    };
    let waiting = |status: String| match &member.waiting {
        Some(Waiting { kind, minutes, .. }) => {
            format!("{status}, {} waiting{}", kind.as_str(), age(*minutes))
        }
        None => status,
    };
    match (member.retired.as_deref(), member.gone) {
        (Some("unknown"), _) => "retired".into(),
        (Some(at), _) => format!("retired {at}"),
        (None, true) => "gone".into(),
        (None, false) if let Some(host) = &member.host => {
            waiting(mismatch(match &member.unreachable_since {
                Some(since) => crate::away::unreachable(host, since, member.host_out_of_date),
                None => format!("on {host}"),
            }))
        }
        (None, false) => {
            let status = match member.stalled {
                _ if member.trust_dialog => TRUST_DIALOG.into(),
                _ if member.blocked_on_question() => AgentStatus::Blocked.as_str().into(),
                Some(minutes) => format!("stalled{}", age(minutes)),
                None if member.in_review => "in review".into(),
                None => member.status.as_str().into(),
            };
            waiting(mismatch(status))
        }
    }
}

/// A member's cells.
pub fn row(member: &Member) -> Vec<String> {
    let place = match &member.tab {
        Some(tab) => format!("{tab}/{}", member.pane),
        None => member.pane.clone(),
    };
    let name = match (member.lead, member.released) {
        (true, _) if member.unsandboxed.is_some() => format!("{} (lead, unsandboxed)", member.name),
        (true, _) if member.sockets_unblocked.is_some() => {
            format!("{} (lead, sockets open)", member.name)
        }
        (true, _) => format!("{} (lead)", member.name),
        (false, true) => format!("{} (released)", member.name),
        (false, false) if member.unsandboxed.is_some() => format!("{} (unsandboxed)", member.name),
        _ if member.attended => format!("{} (attended)", member.name),
        (false, false) => member.name.clone(),
    };
    let name = match &member.started_by {
        Some(started_by) => format!("{name} by {}", started_by.name),
        None => name,
    };
    vec![
        name,
        label(member),
        member.branch.clone().unwrap_or_else(|| "-".into()),
        member.worktree.clone().unwrap_or_else(|| "-".into()),
        place,
    ]
}

pub fn stray_lines(view: &View) -> String {
    let Some(count) = view.strays.count else {
        return match view.herdr_reachable {
            true => "strays unknown (herdr's agent list unreadable)\n".into(),
            false => "strays unknown (herdr unreachable)\n".into(),
        };
    };
    let noun = if count == 1 { "stray" } else { "strays" };
    let mut out = format!("+{count} {noun} (live in herdr, not in loopherd's ledger)\n");
    if let Some(strays) = &view.strays.agents {
        let rows: Vec<Vec<String>> = strays
            .iter()
            .map(|s| {
                vec![
                    s.pane.clone(),
                    s.cwd
                        .as_ref()
                        .map_or("-".into(), |c| c.display().to_string()),
                    s.title.clone().unwrap_or_default(),
                ]
            })
            .collect();
        let widths = widths(&rows);
        for row in &rows {
            out += &format!("  {}\n", aligned(row, &widths));
        }
    }
    out
}

pub fn widths<'a>(rows: impl IntoIterator<Item = &'a Vec<String>>) -> Vec<usize> {
    let mut widths = vec![];
    for row in rows {
        widths.resize(widths.len().max(row.len()), 0);
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    widths
}

pub fn aligned(row: &[String], widths: &[usize]) -> String {
    let cells: Vec<String> = row
        .iter()
        .zip(widths)
        .map(|(cell, w)| format!("{cell:w$}"))
        .collect();
    cells.join("  ").trim_end().to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::herdr::fake::FakeHerdr;
    use crate::herdr::{Agent, AgentStatus};
    use crate::ledger::{AgentRecord, MemLedger};
    use crate::pause::Pauses;
    use crate::report::Body;
    use crate::report::FileMailboxes;
    use crate::watch::WatchLocks;
    use std::path::Path;

    /// Watch locks a status without mailboxes never probes.
    fn no_watches() -> WatchLocks {
        WatchLocks::in_dir(Path::new("/nonexistent"))
    }

    fn entry(name: &str, herd: Option<&str>, worktree: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: format!("w1:p{name}"),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some(format!("sess-{name}")),
            repo: "/nonexistent/repo".into(),
            worktree: Some(format!("/nonexistent/{worktree}").into()),
            branch: None,
            workspace: "w1".into(),
            workspace_label: Some("main".into()),
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-11-01T00:00:00Z".into(),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: herd.map(str::to_string),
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

    fn agent(name: Option<&str>, pane: &str, status: AgentStatus) -> Agent {
        Agent {
            name: name.map(str::to_string),
            pane_id: pane.into(),
            tab_id: pane.replace(":p", ":t"),
            status,
            session_id: name.map(|n| format!("sess-{n}")),
            launch_pending: false,
            cwd: Some("/src/elsewhere".into()),
            title: Some("poking around".into()),
            display_agent: None,
        }
    }

    fn ledger() -> MemLedger {
        let mut ledger = MemLedger::default();
        for e in [
            entry("zpr-1", Some("prs"), "pr-1"),
            entry("zpr-2", Some("prs"), "pr-2"),
            entry("lh-42", None, "feat-x"),
            entry("old", None, "old-wt"),
        ] {
            ledger.0.insert(e.name.clone(), e);
        }
        ledger
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Working))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Blocked))
            .with_raw_agent(agent(Some("lh-42"), "w1:plh-42", AgentStatus::Idle))
            .with_raw_agent(agent(None, "w2:p7", AgentStatus::Idle))
    }

    const PLAIN: Format = Format::Text { color: false };
    fn not_paused() -> Pauses<'static> {
        Pauses::under(Path::new("/nonexistent"))
    }

    /// A config root with a `paused` dir and an empty `herds` dir.
    fn root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("paused")).unwrap();
        std::fs::create_dir(dir.path().join("herds")).unwrap();
        dir
    }

    /// A config root pausing `prs` since 09:00, with `reason`.
    fn paused_prs(reason: Option<&str>) -> tempfile::TempDir {
        let dir = root();
        let pause = serde_json::json!({"since": "2026-11-05T09:00:00Z", "reason": reason});
        std::fs::write(dir.path().join("paused/prs"), pause.to_string()).unwrap();
        dir
    }

    #[test]
    fn a_paused_herds_header_says_since_when_and_why() {
        let herdr = herdr();
        let ledger = ledger();
        for (reason, header) in [
            (
                Some("freeze"),
                "prs  paused since 2026-11-05T09:00:00Z — freeze\n",
            ),
            (None, "prs  paused since 2026-11-05T09:00:00Z\n"),
        ] {
            let paused = paused_prs(reason);
            let out = status(
                &herdr,
                &ledger,
                &Pauses::under(paused.path()),
                None,
                Options::default(),
                PLAIN,
                None,
                &no_watches(),
                &HerdsAway::default(),
                None,
            )
            .unwrap();
            assert!(out.stdout.starts_with(header), "{}", out.stdout);
            assert!(out.stdout.contains("\nungrouped\n"), "{}", out.stdout);
        }
    }

    #[test]
    fn a_paused_herd_shows_with_only_retired_members_or_only_a_herd_file() {
        let mut ledger = ledger();
        for name in ["zpr-1", "zpr-2"] {
            ledger.0.get_mut(name).unwrap().retired = true;
        }
        let root = paused_prs(None);
        let docs = r#"{"since": "2026-11-05T10:00:00Z", "reason": null}"#;
        std::fs::write(root.path().join("paused/docs"), docs).unwrap();
        std::fs::write(root.path().join("herds/docs.toml"), "repo = \"/r\"\n").unwrap();
        let paths = Pauses::under(root.path());

        let out = status(
            &herdr(),
            &ledger,
            &paths,
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout.starts_with(
                "docs  paused since 2026-11-05T10:00:00Z\n\
                 prs  paused since 2026-11-05T09:00:00Z\n\
                 ungrouped\n"
            ),
            "{}",
            out.stdout
        );
        let json = status(
            &herdr(),
            &ledger,
            &paths,
            None,
            Options::default(),
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        );
        let json: serde_json::Value = serde_json::from_str(&json.unwrap().stdout).unwrap();
        assert_eq!(json["herds"][1]["name"], "prs");
        assert_eq!(json["herds"][1]["paused"]["since"], "2026-11-05T09:00:00Z");
        assert_eq!(json["herds"][1]["members"], serde_json::json!([]));
    }

    #[test]
    fn a_pause_for_a_herd_with_no_herd_file_and_no_members_is_not_shown() {
        let root = root();
        let gone = r#"{"since": "2026-11-05T10:00:00Z", "reason": null}"#;
        std::fs::write(root.path().join("paused/gone"), gone).unwrap();

        let out = status(
            &herdr(),
            &ledger(),
            &Pauses::under(root.path()),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(!out.stdout.contains("gone  paused"), "{}", out.stdout);
        assert_eq!(out.stderr, "");
    }

    #[test]
    fn an_unreadable_pause_warns_and_shows_the_herd_paused_with_its_time_unknown() {
        let root = root();
        std::fs::write(root.path().join("paused/prs"), "").unwrap();
        let paths = Pauses::under(root.path());

        let out = status(
            &herdr(),
            &ledger(),
            &paths,
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout.starts_with("prs  paused (time unknown)\n"),
            "{}",
            out.stdout
        );
        assert!(
            out.stderr
                .starts_with("warning: prs's pause is unreadable, counted as paused: "),
            "{}",
            out.stderr
        );
        assert_eq!(out.code, 0);
        let json = status(
            &herdr(),
            &ledger(),
            &paths,
            None,
            Options::default(),
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        );
        let json: serde_json::Value = serde_json::from_str(&json.unwrap().stdout).unwrap();
        assert_eq!(
            json["herds"][0]["paused"],
            serde_json::json!({"since": null, "reason": null})
        );
    }

    /// `status`'s text for a config root, after `prepare` mangles its paused dir.
    fn status_with_paused_dir(prepare: impl Fn(&Path)) -> Output {
        use std::os::unix::fs::PermissionsExt;
        let root = paused_prs(None);
        let paused = root.path().join("paused");
        prepare(&paused);
        let out = status(
            &herdr(),
            &ledger(),
            &Pauses::under(root.path()),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        );
        std::fs::set_permissions(&paused, std::fs::Permissions::from_mode(0o755)).ok();
        out.unwrap()
    }

    #[test]
    fn a_paused_dir_that_cannot_be_read_fails_closed_for_each_known_herd() {
        use std::os::unix::fs::PermissionsExt;
        let file_in_its_place = |dir: &Path| {
            std::fs::remove_dir_all(dir).unwrap();
            std::fs::write(dir, "").unwrap();
        };
        let mode_000 = |dir: &Path| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap()
        };
        for prepare in [&file_in_its_place as &dyn Fn(&Path), &mode_000] {
            let out = status_with_paused_dir(prepare);
            assert!(
                out.stdout.starts_with("prs  paused (time unknown)\n"),
                "{}",
                out.stdout
            );
            assert!(
                out.stderr
                    .starts_with("warning: prs's pause is unreadable, counted as paused: "),
                "{}",
                out.stderr
            );
        }
    }

    #[test]
    fn a_paused_dir_that_cannot_be_listed_still_shows_each_known_herds_pause() {
        use std::os::unix::fs::PermissionsExt;
        let out = status_with_paused_dir(|dir| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).unwrap()
        });
        assert!(
            out.stdout
                .starts_with("prs  paused since 2026-11-05T09:00:00Z\n"),
            "{}",
            out.stdout
        );
        assert_eq!(out.stderr, "");
    }

    /// A config root pausing `docs`, which has a herd file and no ledger members.
    fn paused_docs() -> tempfile::TempDir {
        let root = root();
        let docs = r#"{"since": "2026-11-05T10:00:00Z", "reason": null}"#;
        std::fs::write(root.path().join("paused/docs"), docs).unwrap();
        std::fs::write(root.path().join("herds/docs.toml"), "repo = \"/r\"\n").unwrap();
        root
    }

    #[test]
    fn herd_files_that_cannot_be_listed_warn_that_memberless_pauses_are_hidden() {
        use std::os::unix::fs::PermissionsExt;
        let root = paused_docs();
        let herds = root.path().join("herds");
        std::fs::set_permissions(&herds, std::fs::Permissions::from_mode(0o000)).unwrap();

        let out = status(
            &herdr(),
            &ledger(),
            &Pauses::under(root.path()),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        );
        std::fs::set_permissions(&herds, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = out.unwrap();
        assert!(!out.stdout.contains("docs  paused"), "{}", out.stdout);
        assert!(
            out.stderr.starts_with(
                "warning: can't list herd files, so a paused herd with no members isn't shown: read "
            ),
            "{}",
            out.stderr
        );
    }

    #[test]
    fn no_config_dir_warns_that_memberless_pauses_are_hidden() {
        let root = paused_docs();
        let pauses = Pauses {
            store: &crate::pause::FilePaused::new(&root.path().join("paused")),
            herds: &crate::herd::FileHerds::unplaced(),
        };

        let out = status(
            &herdr(),
            &ledger(),
            &pauses,
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(!out.stdout.contains("docs  paused"), "{}", out.stdout);
        assert_eq!(
            out.stderr,
            "warning: no config dir (set HOME, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR), \
             so a paused herd with no members isn't shown\n"
        );
    }

    #[test]
    fn a_hand_edited_reason_cannot_split_the_header() {
        let root = root();
        let pause = r#"{"since": "2026-11-05T09:00:00Z", "reason": "a\nungrouped\u001b[2J"}"#;
        std::fs::write(root.path().join("paused/prs"), pause).unwrap();

        let out = status(
            &herdr(),
            &ledger(),
            &Pauses::under(root.path()),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout.starts_with(
                "prs  paused since 2026-11-05T09:00:00Z — a\\u{a}ungrouped\\u{1b}[2J\n"
            ),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn json_gives_each_herd_its_pause_or_null() {
        let ledger = ledger();
        let paused = paused_prs(Some("freeze"));
        let json = |paths: &Pauses| {
            let out = status(
                &herdr(),
                &ledger,
                paths,
                None,
                Options::default(),
                Format::Json,
                None,
                &no_watches(),
                &HerdsAway::default(),
                None,
            )
            .unwrap();
            serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap()["herds"][0]["paused"]
                .clone()
        };
        assert_eq!(
            json(&Pauses::under(paused.path())),
            serde_json::json!({"since": "2026-11-05T09:00:00Z", "reason": "freeze"})
        );
        assert_eq!(json(&not_paused()), serde_json::Value::Null);
    }

    #[test]
    fn prints_members_by_herd_then_ungrouped_with_gone_hinted_and_strays_counted() {
        let herdr = herdr();
        let ledger = ledger();
        let before = ledger.0.clone();
        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            out.stdout,
            "\
prs
  zpr-2  blocked  -  pr-2    w1:tzpr-2/w1:pzpr-2
  zpr-1  working  -  pr-1    w1:tzpr-1/w1:pzpr-1
ungrouped
  lh-42  idle     -  feat-x  w1:tlh-42/w1:plh-42
  old    gone     -  old-wt  w1:pold
+1 stray (live in herdr, not in loopherd's ledger)
gone: no live agent matches it; `loopherd revive` can bring it back
"
        );
        assert_eq!(out.stderr, "");
        assert_eq!(out.code, 0);
        assert_eq!(herdr.mutations(), 0);
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn a_herds_status_shows_that_herd_alone_without_strays_or_other_herds_pauses() {
        let herdr = herdr();
        let mut ledger = ledger();
        let mut retired = entry("zpr-0", Some("prs"), "pr-0");
        retired.retired = true;
        let mut other = entry("zq-1", Some("other"), "q-1");
        other.retired = true;
        for e in [retired, other, entry("zq-2", Some("other"), "q-2")] {
            ledger.0.insert(e.name.clone(), e);
        }
        let paused = root();
        let pause = serde_json::json!({"since": "2026-11-05T09:00:00Z", "reason": "x"});
        std::fs::write(paused.path().join("paused/other"), pause.to_string()).unwrap();
        let pauses = Pauses::under(paused.path());

        let text = herd_status(
            &herdr,
            &ledger,
            &pauses,
            None,
            true,
            PLAIN,
            "prs",
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json = herd_status(
            &herdr,
            &ledger,
            &pauses,
            None,
            false,
            Format::Json,
            "prs",
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        );
        let json: serde_json::Value = serde_json::from_str(&json.unwrap().stdout).unwrap();

        assert_eq!(
            text.stdout,
            "\
prs
  zpr-2  blocked  -  pr-2  w1:tzpr-2/w1:pzpr-2
  zpr-1  working  -  pr-1  w1:tzpr-1/w1:pzpr-1
retired
  zpr-0  retired  -  pr-0  w1:pzpr-0
"
        );
        assert_eq!((text.stderr.as_str(), text.code), ("", 0));
        assert_eq!(json["herds"].as_array().unwrap().len(), 1);
        assert_eq!(json["herds"][0]["name"], "prs");
        assert_eq!(json["ungrouped"], serde_json::json!([]));
        assert!(json.get("strays").is_none(), "{json}");
        assert!(json.get("shepherds").is_none(), "{json}");
    }

    #[test]
    fn a_worker_running_without_its_sandbox_is_marked_unsandboxed() {
        let herdr = herdr().with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Working));
        let mut ledger = ledger();
        let mut worker = entry("zpr-1", Some("prs"), "zpr-1");
        worker.unsandboxed = Some("bubblewrap not installed".into());
        ledger.0.insert(worker.name.clone(), worker);

        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout.contains("  zpr-1 (unsandboxed)  working"),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_lead_running_without_its_sandbox_is_marked_unsandboxed() {
        let herdr = herdr().with_raw_agent(agent(
            Some("lead-prs"),
            "w1:plead-prs",
            AgentStatus::Working,
        ));
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        lead.unsandboxed = Some("bubblewrap not installed".into());
        ledger.0.insert(lead.name.clone(), lead);

        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout
                .contains("  lead-prs (lead, unsandboxed)  working"),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_lead_whose_sandbox_cant_block_unix_sockets_is_marked_sockets_open() {
        let herdr = herdr().with_raw_agent(agent(
            Some("lead-prs"),
            "w1:plead-prs",
            AgentStatus::Working,
        ));
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        lead.sockets_unblocked = Some("Claude Code finds no seccomp filter".into());
        ledger.0.insert(lead.name.clone(), lead);

        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout
                .contains("  lead-prs (lead, sockets open)  working"),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_herds_lead_comes_first_in_its_herd_marked_as_the_lead() {
        let herdr = herdr().with_raw_agent(agent(
            Some("lead-prs"),
            "w1:plead-prs",
            AgentStatus::Working,
        ));
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);

        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            out.stdout.starts_with(
                "\
prs
  lead-prs (lead)  working  -  lead-prs  w1:tlead-prs/w1:plead-prs
  zpr-2            blocked  -  pr-2      w1:tzpr-2/w1:pzpr-2
"
            ),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_member_names_who_started_it_in_text_and_json() {
        let herdr =
            herdr().with_raw_agent(agent(Some("grill-1"), "w1:pgrill-1", AgentStatus::Idle));
        let mut ledger = ledger();
        let mut grill = entry("grill-1", Some("prs"), "grill-1");
        grill.attended = Some(Default::default());
        grill.started_by = Some(crate::ledger::StartedBy {
            person: "p-alice".into(),
            name: "alice".into(),
        });
        ledger.0.insert(grill.name.clone(), grill);
        let run = |format| {
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                Options::default(),
                format,
                None,
                &no_watches(),
                &HerdsAway::default(),
                None,
            );
            out.unwrap().stdout
        };

        let text = run(PLAIN);
        let json: serde_json::Value = serde_json::from_str(&run(Format::Json)).unwrap();

        assert!(
            text.contains("  grill-1 (attended) by alice  idle"),
            "{text}"
        );
        let members = json["herds"][0]["members"].as_array().unwrap();
        let started_by = |name: &str| {
            let member = members.iter().find(|m| m["name"] == name).unwrap();
            member["started_by"].clone()
        };
        assert_eq!(
            started_by("grill-1"),
            serde_json::json!({"person": "p-alice", "name": "alice"})
        );
        assert_eq!(started_by("zpr-2"), serde_json::Value::Null);
    }

    #[test]
    fn a_member_hosted_elsewhere_shows_its_host_in_place_of_a_pane_state() {
        let herdr = herdr().with_raw_agent(agent(Some("lap-1"), "w1:plap-1", AgentStatus::Working));
        let mut ledger = ledger();
        let mut away = entry("lap-1", Some("prs"), "lap-1");
        away.host = Some("laptop".into());
        ledger.0.insert(away.name.clone(), away);
        let run = |format| {
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                Options::default(),
                format,
                None,
                &no_watches(),
                &HerdsAway::default(),
                None,
            );
            out.unwrap().stdout
        };

        let text = run(PLAIN);
        let json: serde_json::Value = serde_json::from_str(&run(Format::Json)).unwrap();

        let row = text.lines().find(|l| l.contains("lap-1")).unwrap();
        assert_eq!(
            row.split_whitespace().take(3).collect::<Vec<_>>(),
            ["lap-1", "on", "laptop"]
        );
        let members = json["herds"][0]["members"].as_array().unwrap();
        let away = members.iter().find(|m| m["name"] == "lap-1").unwrap();
        assert_eq!(
            (away["host"].as_str(), &away["gone"]),
            (Some("laptop"), &serde_json::json!(false))
        );
    }

    #[test]
    fn a_member_on_a_disconnected_host_reads_unreachable_and_its_waiting_step_is_shown() {
        let herdr = herdr();
        let mut ledger = ledger();
        for (name, host) in [("lap-1", "laptop"), ("lap-2", "laptop"), ("old-1", "tower")] {
            let mut away = entry(name, Some("prs"), name);
            away.host = Some(host.into());
            ledger.0.insert(away.name.clone(), away);
        }
        let mut gone_home = entry("cloud-1", Some("prs"), "cloud-1");
        gone_home.host = Some("cloud".into());
        ledger.0.insert(gone_home.name.clone(), gone_home);
        let mut away = HerdsAway::default();
        let prs = crate::away::Away::of(&serde_json::json!({
            "hosts": {
                "laptop": {"connected": false, "since": "2026-12-19T10:00:00Z"},
                "cloud": {"connected": true, "since": "2026-12-19T09:00:00Z"},
                "tower": {"connected": false, "since": "2026-12-19T08:00:00Z", "out_of_date": true},
            },
            "waiting": {
                "lap-1": {"step": "after_merge", "host": "laptop"},
                "cloud-1": {"step": "tell", "host": "cloud"},
            },
        }));
        away.insert("prs", prs);
        let run = |format| {
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                Options::default(),
                format,
                None,
                &no_watches(),
                &away,
                None,
            );
            out.unwrap().stdout
        };

        let text = run(PLAIN);
        let json: serde_json::Value = serde_json::from_str(&run(Format::Json)).unwrap();

        let status_of = |name: &str| {
            let row = text.lines().find(|l| l.contains(name)).unwrap();
            row.split("  ")
                .filter(|c| !c.trim().is_empty())
                .nth(1)
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(
            status_of("lap-1"),
            "on laptop, unreachable since 2026-12-19T10:00:00Z"
        );
        assert_eq!(status_of("cloud-1"), "on cloud");
        assert_eq!(
            status_of("old-1"),
            "on tower, which looks out of date; update loopherd there"
        );
        let waiting: Vec<&str> = text.lines().filter(|l| l.contains("waiting:")).collect();
        assert_eq!(
            waiting,
            ["  waiting: after_merge for lap-1, laptop disconnected since 2026-12-19T10:00:00Z"]
        );
        let members = json["herds"][0]["members"].as_array().unwrap();
        let lap_1 = members.iter().find(|m| m["name"] == "lap-1").unwrap();
        assert_eq!(lap_1["unreachable_since"], "2026-12-19T10:00:00Z");
        assert_eq!(
            json["herds"][0]["waiting"],
            serde_json::json!([{
                "member": "lap-1", "step": "after_merge", "host": "laptop",
                "since": "2026-12-19T10:00:00Z",
            }])
        );
    }

    #[test]
    fn a_herd_another_device_hosts_here_gets_one_line_saying_so_and_since_when_it_is_away() {
        struct Desk;
        impl crate::broker::Elsewhere for Desk {
            fn label(&self) -> &str {
                "desk"
            }
            fn serves(&self) -> bool {
                true
            }
            fn send(
                &self,
                _: &str,
                _: &str,
                _: &crate::host_loop::requests::Request,
                _: Duration,
            ) -> Result<crate::host_loop::requests::Done> {
                bail!("status sends nothing")
            }
            fn hosted_elsewhere(&self) -> Result<Vec<crate::away::HostedHerd>> {
                let hosted = |herd: &str, since: Option<&str>| crate::away::HostedHerd {
                    herd: herd.into(),
                    host: "laptop".into(),
                    unreachable_since: since.map(str::to_string),
                    out_of_date: herd == "gamma",
                };
                let since = Some("2026-12-20T10:00:00Z");
                Ok(vec![
                    hosted("alpha", since),
                    hosted("beta", None),
                    hosted("gamma", since),
                ])
            }
        }
        let ledger = ledger();
        let run = |format, only| {
            let away = crate::away::read(Some(&Desk), &ledger, only);
            let out = status(
                &herdr(),
                &ledger,
                &not_paused(),
                None,
                Options::default(),
                format,
                None,
                &no_watches(),
                &away,
                None,
            );
            out.unwrap().stdout
        };

        let text = run(PLAIN, None);
        let json: serde_json::Value = serde_json::from_str(&run(Format::Json, None)).unwrap();
        let one_herd = run(PLAIN, Some("prs"));

        let hosted: Vec<&str> = text.lines().filter(|l| l.contains("hosted")).collect();
        assert_eq!(
            hosted,
            [
                "alpha: hosted on laptop, unreachable since 2026-12-20T10:00:00Z",
                "beta: hosted on laptop",
                "gamma: hosted on laptop, which looks out of date; update loopherd there",
            ]
        );
        assert_eq!(
            json["hosted_elsewhere"],
            serde_json::json!([
                {"herd": "alpha", "host": "laptop", "unreachable_since": "2026-12-20T10:00:00Z"},
                {"herd": "beta", "host": "laptop"},
                {"herd": "gamma", "host": "laptop", "unreachable_since": "2026-12-20T10:00:00Z", "out_of_date": true},
            ])
        );
        assert!(!one_herd.contains("hosted"), "{one_herd}");
    }

    #[test]
    fn a_member_reads_unreachable_only_from_its_own_herds_hosts() {
        let herdr = herdr();
        let mut ledger = ledger();
        for (name, herd) in [("lap-1", "prs"), ("lap-2", "docs")] {
            let mut member = entry(name, Some(herd), name);
            member.host = Some("laptop".into());
            ledger.0.insert(member.name.clone(), member);
        }
        let fold = |connected: bool| {
            crate::away::Away::of(&serde_json::json!({
                "hosts": {"laptop": {"connected": connected, "since": "2026-12-19T10:00:00Z"}},
            }))
        };
        let mut away = HerdsAway::default();
        away.insert("prs", fold(true));
        away.insert("docs", fold(false));

        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            Format::Json,
            None,
            &no_watches(),
            &away,
            None,
        );

        let json: serde_json::Value = serde_json::from_str(&out.unwrap().stdout).unwrap();
        let unreachable: Vec<(&str, &serde_json::Value)> = json["herds"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|h| h["members"].as_array().unwrap())
            .map(|m| (m["name"].as_str().unwrap(), &m["unreachable_since"]))
            .filter(|(name, _)| name.starts_with("lap-"))
            .collect();
        assert_eq!(
            unreachable,
            [
                ("lap-2", &serde_json::json!("2026-12-19T10:00:00Z")),
                ("lap-1", &serde_json::Value::Null),
            ]
        );
    }

    #[test]
    fn an_attended_member_is_marked_attended_in_text_and_json() {
        let herdr =
            herdr().with_raw_agent(agent(Some("grill-1"), "w1:pgrill-1", AgentStatus::Idle));
        let mut ledger = ledger();
        let mut grill = entry("grill-1", Some("prs"), "grill-1");
        grill.attended = Some(Default::default());
        ledger.0.insert(grill.name.clone(), grill);
        let run = |format| {
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                Options::default(),
                format,
                None,
                &no_watches(),
                &HerdsAway::default(),
                None,
            );
            out.unwrap().stdout
        };

        let text = run(PLAIN);
        let json: serde_json::Value = serde_json::from_str(&run(Format::Json)).unwrap();

        assert!(text.contains("  grill-1 (attended)  idle"), "{text}");
        let members = json["herds"][0]["members"].as_array().unwrap();
        let attended = |name: &str| {
            let member = members.iter().find(|m| m["name"] == name).unwrap();
            member["attended"].clone()
        };
        assert_eq!(attended("grill-1"), true);
        assert_eq!(attended("zpr-2"), false);
    }

    #[test]
    fn with_herdr_unreachable_prints_the_ledger_as_unknown_warns_and_exits_2() {
        let mut herdr = herdr();
        herdr.unreachable = true;
        let out = status(
            &herdr,
            &ledger(),
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            out.stdout,
            "\
prs
  zpr-1  unknown  -  pr-1    w1:pzpr-1
  zpr-2  unknown  -  pr-2    w1:pzpr-2
ungrouped
  lh-42  unknown  -  feat-x  w1:plh-42
  old    unknown  -  old-wt  w1:pold
strays unknown (herdr unreachable)
"
        );
        assert_eq!(
            out.stderr,
            "warning: herdr unreachable, every status is unknown: herdr server not running\n"
        );
        assert_eq!(out.code, 2);
    }

    #[test]
    fn all_and_strays_add_retired_and_stray_sections_and_color_greys_gone_rows() {
        let mut ledger = ledger();
        ledger.0.get_mut("zpr-1").unwrap().retired = true;
        let out = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            Options {
                all: true,
                strays: true,
            },
            Format::Text { color: true },
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            out.stdout,
            "\
prs
  zpr-2  blocked  -  pr-2    w1:tzpr-2/w1:pzpr-2
ungrouped
  lh-42  idle     -  feat-x  w1:tlh-42/w1:plh-42
  \x1b[2mold    gone     -  old-wt  w1:pold\x1b[0m
retired
  zpr-1  retired  -  pr-1    w1:tzpr-1/w1:pzpr-1
+1 stray (live in herdr, not in loopherd's ledger)
  w2:p7  /src/elsewhere  poking around
gone: no live agent matches it; `loopherd revive` can bring it back
"
        );
    }

    #[test]
    fn all_marks_a_released_entry_in_the_retired_section() {
        let mut ledger = ledger();
        let zpr = ledger.0.get_mut("zpr-1").unwrap();
        zpr.retired = true;
        zpr.released_at = Some("2026-11-17T12:00:00Z".into());
        let options = Options {
            all: true,
            strays: false,
        };

        let text = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            options,
            Format::Text { color: false },
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            options,
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(
            text.stdout
                .contains("retired\n  zpr-1 (released)  retired  -  pr-1"),
            "{}",
            text.stdout
        );
        let json: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(json["retired"][0]["released"], true);
    }

    #[test]
    fn all_marks_each_retired_row_retired_with_its_time_even_when_grepped_alone() {
        let mut ledger = ledger();
        let old = ledger.0.get_mut("old").unwrap();
        old.retired = true;
        old.retired_at = Some("2026-11-17T08:00:00Z".into());
        let all = Options {
            all: true,
            strays: false,
        };

        let text = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            all,
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            all,
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        let row = text.stdout.lines().find(|l| l.contains("old")).unwrap();
        assert_eq!(
            row,
            "  old    retired 2026-11-17T08:00:00Z  -  old-wt  w1:pold"
        );
        let live = text.stdout.lines().find(|l| l.contains("lh-42")).unwrap();
        assert_eq!(live, "  lh-42  idle     -  feat-x  w1:tlh-42/w1:plh-42");
        let json: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(json["retired"][0]["retired"], "2026-11-17T08:00:00Z");
        assert_eq!(json["ungrouped"][0]["retired"], serde_json::Value::Null);
    }

    #[test]
    fn a_retired_entry_with_no_recorded_time_is_still_marked_retired() {
        let mut ledger = ledger();
        ledger.0.get_mut("old").unwrap().retired = true;
        let all = Options {
            all: true,
            strays: false,
        };

        let json = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            all,
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();

        let json: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(json["retired"][0]["retired"], "unknown");
    }

    #[test]
    fn all_marks_a_herd_with_only_retired_entries_instead_of_a_bare_header() {
        let mut ledger = ledger();
        for name in ["zpr-1", "zpr-2"] {
            ledger.0.get_mut(name).unwrap().retired = true;
        }
        let all = Options {
            all: true,
            strays: false,
        };
        let out = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            all,
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        assert!(
            out.stdout.starts_with("prs (retired only)\nungrouped\n"),
            "{}",
            out.stdout
        );
    }

    fn post(dir: &Path, name: &str, at: &str, body: crate::report::Body) {
        let at = humantime::parse_rfc3339(at).unwrap();
        FileMailboxes::at(dir)
            .append(name, &crate::report::Entry::new(at, body))
            .unwrap();
    }

    fn subagent(
        id: &str,
        kind: &str,
        session: &str,
        meta: Option<&Path>,
    ) -> crate::report::Subagent {
        crate::report::Subagent {
            id: id.into(),
            agent_type: kind.into(),
            description: None,
            session: Some(session.into()),
            meta: meta.map(Path::to_path_buf),
        }
    }

    fn stop_with(subagents: u32) -> crate::report::Body {
        use crate::report::{Background, Stop, Tally};
        crate::report::Body::Stop(Stop {
            background: Tally::Known(Background {
                subagents,
                ..Default::default()
            }),
            crons: Tally::Known(0),
            error: None,
            session: Some("sess-lh-42".into()),
            context: None,
            limit: None,
            window: None,
        })
    }

    #[test]
    fn json_lists_each_members_running_subagents_with_their_descriptions_once_claude_wrote_them() {
        use crate::report::Body::{SubagentStart, SubagentStop};
        let mail = tempfile::tempdir().unwrap();
        let meta = mail.path().join("agent-a1.meta.json");
        std::fs::write(
            &meta,
            r#"{"agentType": "reviewer", "description": "Review PR 325 round 1"}"#,
        )
        .unwrap();
        let m = mail.path();
        post(
            m,
            "zpr-1",
            "2026-11-21T10:00:00Z",
            SubagentStart(subagent("a1", "reviewer", "sess-zpr-1", Some(&meta))),
        );
        post(
            m,
            "zpr-1",
            "2026-11-21T10:01:00Z",
            SubagentStart(subagent("a2", "builder", "sess-zpr-1", None)),
        );
        post(
            m,
            "zpr-1",
            "2026-11-21T10:02:00Z",
            SubagentStop(subagent("a2", "builder", "sess-zpr-1", None)),
        );
        post(
            m,
            "zpr-1",
            "2026-11-21T10:03:00Z",
            SubagentStart(subagent("a3", "scout", "sess-zpr-1", None)),
        );
        post(
            m,
            "zpr-2",
            "2026-11-21T10:00:00Z",
            SubagentStart(subagent("b1", "reviewer", "before-clear", None)),
        );
        post(
            m,
            "lh-42",
            "2026-11-21T10:00:00Z",
            SubagentStart(subagent("c1", "reviewer", "sess-lh-42", None)),
        );
        post(m, "lh-42", "2026-11-21T10:01:00Z", stop_with(1));
        post(
            m,
            "lh-42",
            "2026-11-21T10:02:00Z",
            SubagentStart(subagent("c2", "reviewer", "sess-lh-42", None)),
        );
        post(m, "lh-42", "2026-11-21T10:05:00Z", stop_with(0));
        post(
            m,
            "old",
            "2026-11-21T10:00:00Z",
            SubagentStart(subagent("d1", "reviewer", "sess-old", None)),
        );
        let subagents = Subagents {
            mailboxes: &FileMailboxes::at(m),
            now: humantime::parse_rfc3339("2026-11-21T10:04:30Z").unwrap(),
        };

        let out = status(
            &herdr(),
            &ledger(),
            &not_paused(),
            None,
            Options::default(),
            Format::Json,
            Some(&subagents),
            &WatchLocks::in_dir(m),
            &crate::away::HerdsAway::default(),
            None,
        )
        .unwrap();

        let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        let members = &json["herds"][0]["members"];
        assert_eq!(members[0]["name"], "zpr-2");
        assert_eq!(members[0]["subagents"], serde_json::json!([]));
        assert_eq!(members[1]["name"], "zpr-1");
        assert_eq!(
            members[1]["subagents"],
            serde_json::json!([
                {"id": "a1", "type": "reviewer", "description": "Review PR 325 round 1",
                    "started": "2026-11-21T10:00:00.000000000Z"},
                {"id": "a3", "type": "scout", "description": null,
                    "started": "2026-11-21T10:03:00.000000000Z"},
            ])
        );
        let ungrouped = json["ungrouped"].as_array().unwrap();
        let named = |name: &str| {
            ungrouped
                .iter()
                .find(|m| m["name"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(named("lh-42")["subagents"], serde_json::json!([]));
        assert_eq!(named("old")["gone"], true);
        assert_eq!(named("old")["subagents"], serde_json::json!([]));
    }

    #[test]
    fn a_lead_s_row_shows_how_long_its_oldest_question_or_gate_request_has_waited() {
        use crate::report::Kind;
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let herdr =
            herdr().with_raw_agent(agent(Some("lead-prs"), "w1:plead-prs", AgentStatus::Idle));
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let store = FileMailboxes::at(m);
        let at = |now: &str| Subagents {
            mailboxes: &store,
            now: humantime::parse_rfc3339(now).unwrap(),
        };
        let lead_row = |now: &str| {
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                Options::default(),
                PLAIN,
                Some(&at(now)),
                &WatchLocks::in_dir(m),
                &crate::away::HerdsAway::default(),
                None,
            )
            .unwrap();
            let line = out.stdout.lines().find(|l| l.contains("lead-prs (lead)"));
            line.unwrap().to_string()
        };
        let in_the_view = |now: &str| {
            let read = read(
                &herdr,
                &ledger,
                &not_paused(),
                Options::default(),
                Some(&at(now)),
                None,
            );
            let read = read.unwrap();
            let lead = read.view.herds[0].members.iter().find(|m| m.lead);
            label(lead.unwrap())
        };

        assert!(lead_row("2026-11-24T23:00:00Z").contains("  idle  "));
        post(
            m,
            "lead-prs",
            "2026-11-24T23:22:00Z",
            Body::report(Kind::Gate, "Gate request: #424"),
        );
        assert!(lead_row("2026-11-24T23:40:00Z").contains("  idle  "));
        crate::awaiting::mark(&FileMailboxes::at(m), "w1:plead-prs", "lead-prs").unwrap();
        let row = lead_row("2026-11-24T23:40:00Z");
        assert!(row.contains("  idle, gate waiting 18m  "), "{row}");
        post(
            m,
            "lead-prs",
            "2026-11-24T23:30:00Z",
            Body::report(Kind::Question, "which DB?"),
        );
        let row = lead_row("2026-11-24T23:40:00Z");
        assert!(row.contains("  blocked, question waiting 10m  "), "{row}");
        assert_eq!(
            in_the_view("2026-11-24T23:40:00Z"),
            "blocked, question waiting 10m"
        );
        post(m, "lead-prs", "2026-11-24T23:45:00Z", Body::Answered {});
        post(
            m,
            "lead-prs",
            "2026-11-24T23:50:00Z",
            Body::report(Kind::Question, "which DB?"),
        );
        crate::awaiting::mark(&FileMailboxes::at(m), "w1:plead-prs", "lead-prs").unwrap();
        assert!(lead_row("2026-11-25T00:02:00Z").contains("  blocked, question waiting 12m  "));
        post(m, "lead-prs", "2026-11-25T00:03:00Z", Body::Answered {});
        assert!(lead_row("2026-11-25T00:10:00Z").contains("  idle  "));
    }

    #[test]
    fn a_herd_member_idle_on_a_paused_stop_past_its_threshold_shows_stalled() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        for name in ["zpr-1", "zpr-2", "lh-42"] {
            post(m, name, "2026-11-21T09:00:00Z", stop_with(1));
        }
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Idle))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Working))
            .with_raw_agent(agent(Some("lh-42"), "w1:plh-42", AgentStatus::Idle));
        let store = FileMailboxes::at(m);
        let at = |now: &str| Subagents {
            mailboxes: &store,
            now: humantime::parse_rfc3339(now).unwrap(),
        };
        let status_at = |now: &str, format: Format| {
            let mailboxes = at(now);
            let options = Options::default();
            status(
                &herdr,
                &ledger(),
                &not_paused(),
                None,
                options,
                format,
                Some(&mailboxes),
                &WatchLocks::in_dir(m),
                &crate::away::HerdsAway::default(),
                None,
            )
            .unwrap()
            .stdout
        };

        assert!(status_at("2026-11-21T09:29:00Z", PLAIN).contains("  zpr-1  idle  "));
        let text = status_at("2026-11-21T09:40:00Z", PLAIN);
        assert!(text.contains("  zpr-1  stalled 40m  "), "{text}");
        assert!(text.contains("  zpr-2  working  "), "{text}");
        assert!(text.contains("  lh-42  idle  "), "{text}");
        let mut attended = ledger();
        attended.0.get_mut("zpr-1").unwrap().attended = Some(Default::default());
        let options = Options::default();
        let mailboxes = at("2026-11-21T09:40:00Z");
        let out = status(
            &herdr,
            &attended,
            &not_paused(),
            None,
            options,
            PLAIN,
            Some(&mailboxes),
            &WatchLocks::in_dir(m),
            &crate::away::HerdsAway::default(),
            None,
        );
        assert!(!out.unwrap().stdout.contains("stalled"));
        let json = status_at("2026-11-21T09:40:00Z", Format::Json);
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        let members = json["herds"][0]["members"].as_array().unwrap();
        let named = |name: &str| members.iter().find(|m| m["name"] == name).unwrap();
        assert_eq!(named("zpr-1")["stalled"], 40);
        assert_eq!(named("zpr-2").get("stalled"), None);
    }

    #[test]
    fn a_stalled_after_beside_a_misspelled_key_warns_and_uses_the_default() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        post(m, "zpr-1", "2026-11-21T09:00:00Z", stop_with(1));
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            Some("zpr-1"),
            "w1:pzpr-1",
            AgentStatus::Idle,
        ));
        let config = tempfile::tempdir().unwrap();
        let herds = config.path().join("herds");
        std::fs::create_dir(&herds).unwrap();
        let herd = "repo = \"/r\"\nstalled_after = 5\nafter_merg = \"x\"\n";
        std::fs::write(herds.join("prs.toml"), herd).unwrap();
        let paths = Paths::under(config.path());
        let queues = Queues {
            paths: &paths,
            timeout: Duration::from_secs(5),
        };
        let mailboxes = Subagents {
            mailboxes: &FileMailboxes::at(m),
            now: humantime::parse_rfc3339("2026-11-21T09:10:00Z").unwrap(),
        };

        let out = status(
            &herdr,
            &ledger(),
            &not_paused(),
            Some(&queues),
            Options::default(),
            PLAIN,
            Some(&mailboxes),
            &WatchLocks::in_dir(m),
            &crate::away::HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(out.stdout.contains("  zpr-1  idle  "), "{}", out.stdout);
        let fallback = "warning: prs's stalled_after is unreadable, using the default 30m: ";
        let fell_back = out.stderr.lines().filter(|l| l.starts_with(fallback));
        assert_eq!(fell_back.count(), 1, "{}", out.stderr);
    }

    #[test]
    fn a_member_waiting_on_a_lock_shows_idle_not_stalled() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        post(m, "zpr-1", "2026-11-21T09:00:00Z", stop_with(1));
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            Some("zpr-1"),
            "w1:pzpr-1",
            AgentStatus::Idle,
        ));
        let config = tempfile::tempdir().unwrap();
        let herds = config.path().join("herds");
        std::fs::create_dir(&herds).unwrap();
        std::fs::write(herds.join("prs.toml"), "repo = \"/r\"\n").unwrap();
        let paths = Paths::under(config.path());
        let refusal = crate::lfs_lock::Refusal {
            path: "a.psd".into(),
            holder: "them".into(),
            since: String::new(),
            kept: vec![],
        };
        crate::lock_wait::LockWaits::of(&paths, "prs")
            .wait("zpr-1", Some("a.psd"), &refusal, SystemTime::now())
            .unwrap();
        let queues = Queues {
            paths: &paths,
            timeout: Duration::from_secs(5),
        };
        let mailboxes = Subagents {
            mailboxes: &FileMailboxes::at(m),
            now: humantime::parse_rfc3339("2026-11-21T09:40:00Z").unwrap(),
        };

        let out = status(
            &herdr,
            &ledger(),
            &not_paused(),
            Some(&queues),
            Options::default(),
            PLAIN,
            Some(&mailboxes),
            &WatchLocks::in_dir(m),
            &crate::away::HerdsAway::default(),
            None,
        )
        .unwrap();

        assert!(out.stdout.contains("  zpr-1  idle  "), "{}", out.stdout);
    }

    fn status_text(herdr: &FakeHerdr, ledger: &MemLedger, dir: &Path) -> String {
        status_as(herdr, ledger, dir, PLAIN)
    }

    fn status_as(herdr: &FakeHerdr, ledger: &MemLedger, dir: &Path, format: Format) -> String {
        let mailboxes = FileMailboxes::at(dir);
        let mailboxes = Subagents {
            mailboxes: &mailboxes,
            now: humantime::parse_rfc3339("2026-11-25T12:00:00Z").unwrap(),
        };
        let options = Options::default();
        let out = status(
            herdr,
            ledger,
            &not_paused(),
            None,
            options,
            format,
            Some(&mailboxes),
            &WatchLocks::in_dir(dir),
            &crate::away::HerdsAway::default(),
            None,
        );
        out.unwrap().stdout
    }

    fn started_then_done(mailboxes: &Path, name: &str) {
        post(
            mailboxes,
            name,
            "2026-11-25T10:00:00Z",
            Body::Start { resumed: false },
        );
        let done = Body::Done {
            text: "PR #9 open".into(),
        };
        post(mailboxes, name, "2026-11-25T11:00:00Z", done);
    }

    #[test]
    fn a_member_idle_or_done_after_reporting_done_since_its_start_reads_in_review() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        started_then_done(m, "zpr-1");
        started_then_done(m, "zpr-2");
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Idle))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Done))
            .with_raw_agent(agent(Some("lh-42"), "w1:plh-42", AgentStatus::Idle));

        let text = status_text(&herdr, &ledger(), m);

        assert!(text.contains("  zpr-1  in review  "), "{text}");
        assert!(text.contains("  zpr-2  in review  "), "{text}");
        assert!(text.contains("  lh-42  idle  "), "{text}");
    }

    #[test]
    fn a_member_blocked_at_claudes_trust_dialog_reads_stopped_at_trust_dialog() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = herdr();
        herdr.set_status("zpr-1", AgentStatus::Blocked);
        herdr.set_screen(
            "w1:pzpr-1",
            " Trust this folder?\n\n /w/pr-1\n\n \u{276f} No, exit\n   Yes, I trust this folder\n",
        );
        herdr.set_screen(
            "w1:pzpr-2",
            "Allow Bash rm -rf x?\n\u{276f} 1. Yes\n  2. No\n",
        );

        let text = status_text(&herdr, &ledger(), mailboxes.path());

        assert!(
            text.contains("  zpr-1  stopped at trust dialog  "),
            "{text}"
        );
        assert!(text.contains("  zpr-2  blocked  "), "{text}");
        let json = status(
            &herdr,
            &ledger(),
            &not_paused(),
            None,
            Options::default(),
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        let members = &json["herds"][0]["members"];
        let zpr_1 = members
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "zpr-1")
            .unwrap();
        assert_eq!(zpr_1["status"], "blocked");
        assert_eq!(zpr_1["trust_dialog"], true);
    }

    #[test]
    fn a_member_live_in_its_pane_on_another_session_reads_session_mismatch_not_gone() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(Agent {
            session_id: Some("sess-new".into()),
            ..agent(Some("lh-42"), "w1:plh-42", AgentStatus::Working)
        });

        let text = status_text(&herdr, &ledger(), mailboxes.path());

        assert!(
            text.contains("  lh-42  working, session mismatch  "),
            "{text}"
        );
        assert!(
            text.contains(
                "session mismatch: ledger session isn't herdr's; run `loopherd doctor`\n"
            ),
            "{text}"
        );
        assert!(text.contains("  zpr-1  gone  "), "{text}");
    }

    /// `status --json` with herdr showing `lh-42` in its pane on session
    /// `sess-new`, which the ledger doesn't record.
    fn mismatched_json(mailboxes: &Path) -> serde_json::Value {
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(Agent {
                session_id: Some("sess-new".into()),
                ..agent(Some("lh-42"), "w1:plh-42", AgentStatus::Working)
            })
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Working));
        let subagents = Subagents {
            mailboxes: &FileMailboxes::at(mailboxes),
            now: humantime::parse_rfc3339("2026-11-25T12:00:00Z").unwrap(),
        };
        let out = status(
            &herdr,
            &ledger(),
            &not_paused(),
            None,
            Options::default(),
            Format::Json,
            Some(&subagents),
            &WatchLocks::in_dir(mailboxes),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        serde_json::from_str(&out.stdout).unwrap()
    }

    fn json_member<'a>(members: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
        let mut members = members.as_array().unwrap().iter();
        members.find(|m| m["name"] == name).unwrap()
    }

    #[test]
    fn json_flags_a_session_mismatch_and_leaves_the_key_out_without_one() {
        let mailboxes = tempfile::tempdir().unwrap();

        let json = mismatched_json(mailboxes.path());

        let mismatched = json_member(&json["ungrouped"], "lh-42");
        assert_eq!(mismatched["session_mismatch"], true);
        assert_eq!(mismatched["gone"], false);
        let matched = json_member(&json["herds"][0]["members"], "zpr-1");
        assert_eq!(matched["gone"], false);
        assert_eq!(matched.get("session_mismatch"), None);
    }

    #[test]
    fn a_session_mismatched_member_lists_no_subagents_of_either_session() {
        use crate::report::Body::SubagentStart;
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let started = "2026-11-25T11:00:00Z";
        for (id, session) in [("a1", "sess-lh-42"), ("a2", "sess-new")] {
            let subagent = subagent(id, "reviewer", session, None);
            post(m, "lh-42", started, SubagentStart(subagent));
        }
        let matched = subagent("b1", "reviewer", "sess-zpr-1", None);
        post(m, "zpr-1", started, SubagentStart(matched));

        let json = mismatched_json(m);

        let mismatched = json_member(&json["ungrouped"], "lh-42");
        assert_eq!(mismatched["subagents"], serde_json::json!([]));
        let matched = json_member(&json["herds"][0]["members"], "zpr-1");
        assert_eq!(matched["subagents"][0]["id"], "b1");
    }

    #[test]
    fn an_idle_member_is_not_read_for_a_trust_dialog() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = herdr();
        herdr.set_screen("w1:plh-42", "Do you trust this folder?\n");

        let text = status_text(&herdr, &ledger(), mailboxes.path());

        assert!(text.contains("  lh-42  idle  "), "{text}");
    }

    #[test]
    fn a_member_in_review_reads_working_while_herdr_shows_it_working_then_in_review_again() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        started_then_done(m, "zpr-1");
        let herdr = herdr();

        herdr.set_status("zpr-1", AgentStatus::Working);
        let text = status_text(&herdr, &ledger(), m);
        assert!(text.contains("  zpr-1  working  "), "{text}");

        herdr.set_status("zpr-1", AgentStatus::Idle);
        let text = status_text(&herdr, &ledger(), m);
        assert!(text.contains("  zpr-1  in review  "), "{text}");
    }

    #[test]
    fn a_restart_or_revive_after_the_done_report_clears_in_review_until_it_reports_done_again() {
        for resumed in [false, true] {
            let mailboxes = tempfile::tempdir().unwrap();
            let m = mailboxes.path();
            started_then_done(m, "zpr-1");
            post(m, "zpr-1", "2026-11-25T11:30:00Z", Body::Start { resumed });
            let herdr = herdr();
            herdr.set_status("zpr-1", AgentStatus::Done);

            let text = status_text(&herdr, &ledger(), m);
            assert!(
                text.contains("  zpr-1  done  "),
                "resumed {resumed}: {text}"
            );

            let done = Body::Done {
                text: "PR #9 fixed".into(),
            };
            post(m, "zpr-1", "2026-11-25T11:45:00Z", done);
            let text = status_text(&herdr, &ledger(), m);
            assert!(
                text.contains("  zpr-1  in review  "),
                "resumed {resumed}: {text}"
            );
        }
    }

    #[test]
    fn any_report_after_the_done_report_ends_in_review() {
        use crate::report::Kind;
        for kind in [Kind::Question, Kind::Handoff, Kind::Gate, Kind::Note] {
            let mailboxes = tempfile::tempdir().unwrap();
            let m = mailboxes.path();
            started_then_done(m, "zpr-1");
            let later = Body::report(kind, "which base, main or next?");
            post(m, "zpr-1", "2026-11-25T11:30:00Z", later);
            let herdr = herdr();
            herdr.set_status("zpr-1", AgentStatus::Idle);

            let text = status_text(&herdr, &ledger(), m);

            assert!(text.contains("  zpr-1  idle  "), "{kind:?}: {text}");
        }
    }

    #[test]
    fn a_done_before_a_restart_that_followed_its_handoff_keeps_it_in_review_and_waiting() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        started_then_done(m, "zpr-1");
        let handoff = Body::Handoff {
            text: "context limit".into(),
        };
        post(m, "zpr-1", "2026-11-25T11:10:00Z", handoff);
        post(
            m,
            "zpr-1",
            "2026-11-25T11:15:00Z",
            Body::Start { resumed: false },
        );
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Idle))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Working));

        let text = status_text(&herdr, &ledger(), m);

        assert!(text.contains("  zpr-1  in review  "), "{text}");
        assert!(
            text.lines()
                .any(|l| l == "prs  waiting on lead: 1, oldest 60m"),
            "{text}"
        );
    }

    #[test]
    fn a_revive_between_the_handoff_and_its_restart_clears_in_review() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        started_then_done(m, "zpr-1");
        let handoff = Body::Handoff {
            text: "context limit".into(),
        };
        post(m, "zpr-1", "2026-11-25T11:10:00Z", handoff);
        for (at, resumed) in [
            ("2026-11-25T11:12:00Z", true),
            ("2026-11-25T11:15:00Z", false),
        ] {
            post(m, "zpr-1", at, Body::Start { resumed });
        }
        let herdr = herdr();
        herdr.set_status("zpr-1", AgentStatus::Idle);

        let text = status_text(&herdr, &ledger(), m);

        assert!(text.contains("  zpr-1  idle  "), "{text}");
        assert!(!text.contains("waiting on lead"), "{text}");
    }

    #[test]
    fn a_respawn_after_its_last_run_handed_off_reads_herdrs_status() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        started_then_done(m, "zpr-1");
        let handoff = Body::Handoff {
            text: "context limit".into(),
        };
        post(m, "zpr-1", "2026-11-25T11:10:00Z", handoff);
        post(
            m,
            "zpr-1",
            "2026-11-25T11:15:01Z",
            Body::Start { resumed: false },
        );
        let mut ledger = ledger();
        ledger.0.get_mut("zpr-1").unwrap().created = "2026-11-25T11:15:00Z".into();
        let herdr = herdr();
        herdr.set_status("zpr-1", AgentStatus::Idle);

        let text = status_text(&herdr, &ledger, m);

        assert!(text.contains("  zpr-1  idle  "), "{text}");
    }

    #[test]
    fn leads_and_slotless_members_that_reported_done_read_herdrs_status() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        ledger.0.get_mut("zpr-1").unwrap().no_slot = true;
        ledger.0.get_mut("zpr-2").unwrap().attended = Some(Default::default());
        for name in ["lead-prs", "zpr-1", "zpr-2", "lh-42"] {
            started_then_done(m, name);
        }
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("lead-prs"), "w1:plead-prs", AgentStatus::Done))
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Idle))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Done))
            .with_raw_agent(agent(Some("lh-42"), "w1:plh-42", AgentStatus::Idle));

        let text = status_text(&herdr, &ledger, m);

        let status_of = |name: &str| {
            let line = text.lines().find(|l| l.trim_start().starts_with(name));
            line.unwrap()
                .split("  ")
                .filter(|c| !c.is_empty())
                .nth(1)
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(status_of("lead-prs (lead)"), "done", "{text}");
        assert_eq!(status_of("zpr-1"), "idle", "{text}");
        assert_eq!(status_of("zpr-2 (attended)"), "done", "{text}");
        assert_eq!(status_of("lh-42"), "in review", "{text}");
    }

    #[test]
    fn a_member_in_review_sorts_where_a_done_member_does_and_json_marks_it() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let mut ledger = ledger();
        for name in ["prs-a", "prs-b", "prs-c"] {
            let e = entry(name, Some("prs"), name);
            ledger.0.insert(e.name.clone(), e);
        }
        started_then_done(m, "prs-c");
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Working))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Done))
            .with_raw_agent(agent(Some("prs-a"), "w1:pprs-a", AgentStatus::Idle))
            .with_raw_agent(agent(Some("prs-b"), "w1:pprs-b", AgentStatus::Blocked))
            .with_raw_agent(agent(Some("prs-c"), "w1:pprs-c", AgentStatus::Idle));
        let mailboxes = Subagents {
            mailboxes: &FileMailboxes::at(m),
            now: humantime::parse_rfc3339("2026-11-25T12:00:00Z").unwrap(),
        };
        let json = |format| {
            let options = Options::default();
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                options,
                format,
                Some(&mailboxes),
                &WatchLocks::in_dir(m),
                &crate::away::HerdsAway::default(),
                None,
            );
            out.unwrap().stdout
        };

        let json: serde_json::Value = serde_json::from_str(&json(Format::Json)).unwrap();
        let members = json["herds"][0]["members"].as_array().unwrap();
        let order: Vec<_> = members
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(order, ["prs-b", "prs-c", "zpr-2", "prs-a", "zpr-1"]);
        assert_eq!(members[1]["in_review"], true);
        assert_eq!(members[1]["status"], "idle");
        assert_eq!(members[2].get("in_review"), None);
    }

    #[test]
    fn a_lead_parked_while_its_own_watch_runs_is_not_stalled() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        post(m, "lead-prs", "2026-11-21T09:00:00Z", stop_with(1));
        let herdr =
            herdr().with_raw_agent(agent(Some("lead-prs"), "w1:plead-prs", AgentStatus::Idle));
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let lead_row = || {
            let mailboxes = Subagents {
                mailboxes: &FileMailboxes::at(m),
                now: humantime::parse_rfc3339("2026-11-21T09:40:00Z").unwrap(),
            };
            let options = Options::default();
            let out = status(
                &herdr,
                &ledger,
                &not_paused(),
                None,
                options,
                PLAIN,
                Some(&mailboxes),
                &WatchLocks::in_dir(m),
                &crate::away::HerdsAway::default(),
                None,
            );
            let out = out.unwrap().stdout;
            let line = out.lines().find(|l| l.contains("lead-prs (lead)"));
            line.unwrap().to_string()
        };
        let lock = std::fs::File::create(crate::watch::lead_lock_path(m, "lead-prs")).unwrap();
        let watching = crate::lock::Lock::try_take(lock).unwrap().unwrap();

        let row = lead_row();
        assert!(row.contains("  idle  "), "{row}");
        drop(watching);
        let row = lead_row();
        assert!(row.contains("  stalled 40m  "), "{row}");
    }

    #[test]
    fn status_probes_a_leads_watch_lock_only_once_it_is_past_its_threshold() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        post(m, "lead-prs", "2026-11-21T09:00:00Z", stop_with(1));
        let herdr =
            herdr().with_raw_agent(agent(Some("lead-prs"), "w1:plead-prs", AgentStatus::Idle));
        let mut ledger = ledger();
        let mut lead = entry("lead-prs", Some("prs"), "lead-prs");
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let store = FileMailboxes::at(m);
        let probes = std::cell::Cell::new(0);
        let watching = |_: &str| {
            probes.set(probes.get() + 1);
            false
        };
        let lead_stalled_at = |at: &str| {
            let mut view = read_statuses(&herdr, &ledger, Options::default())
                .unwrap()
                .view;
            let subagents = Subagents {
                mailboxes: &store,
                now: humantime::parse_rfc3339(at).unwrap(),
            };
            mark_stalls(&mut view, &subagents, None, &watching);
            let members = view.herds.into_iter().flat_map(|h| h.members);
            members
                .filter(|m| m.name == "lead-prs")
                .map(|m| m.stalled)
                .next()
                .unwrap()
        };

        assert_eq!(lead_stalled_at("2026-11-21T09:10:00Z"), None);
        assert_eq!(probes.get(), 0);
        assert_eq!(lead_stalled_at("2026-11-21T09:40:00Z"), Some(40));
        assert_eq!(probes.get(), 1);
    }

    #[test]
    fn json_has_the_documented_shape() {
        let mut ledger = ledger();
        let old = ledger.0.get_mut("old").unwrap();
        old.retired = true;
        old.retired_at = Some("2026-11-17T08:00:00Z".into());
        ledger.0.get_mut("zpr-1").unwrap().template = Some("pr".into());
        let out = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            Options {
                all: true,
                strays: true,
            },
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        let member = |name: &str, status: &str, gone: bool, wt: &str, pane: &str, tab| {
            serde_json::json!({"name": name, "status": status, "gone": gone, "branch": null,
                "worktree": wt, "pane": pane, "tab": tab, "lead": false, "attended": false, "started_by": null, "template": null, "released": false, "retired": null,
                "subagents": []})
        };
        let mut zpr_1 = member(
            "zpr-1",
            "working",
            false,
            "pr-1",
            "w1:pzpr-1",
            Some("w1:tzpr-1"),
        );
        zpr_1["template"] = "pr".into();
        let mut old = member("old", "unknown", false, "old-wt", "w1:pold", None);
        old["retired"] = "2026-11-17T08:00:00Z".into();
        assert_eq!(
            json,
            serde_json::json!({
                "herdr_reachable": true,
                "shepherds": [],
                "herds": [{"name": "prs", "paused": null, "members": [
                    member("zpr-2", "blocked", false, "pr-2", "w1:pzpr-2", Some("w1:tzpr-2")),
                    zpr_1,
                ], "claimable": null, "unready": null}],
                "ungrouped": [member("lh-42", "idle", false, "feat-x", "w1:plh-42", Some("w1:tlh-42"))],
                "retired": [old],
                "strays": {"count": 1, "agents": [{"pane": "w2:p7", "tab": "w2:t7", "status": "idle",
                    "cwd": "/src/elsewhere", "title": "poking around"}]},
            })
        );

        let default = status(
            &herdr(),
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&default.stdout).unwrap();
        assert_eq!(json.get("retired"), None);
        assert_eq!(json["strays"], serde_json::json!({"count": 1}));
    }

    #[test]
    fn no_path_mutates_herdr_or_writes_the_ledger() {
        for unreachable in [false, true] {
            for (all, strays) in [(false, false), (true, true)] {
                for format in [PLAIN, Format::Text { color: true }, Format::Json] {
                    let mut herdr = herdr();
                    herdr.unreachable = unreachable;
                    let ledger = ledger();
                    let before = ledger.0.clone();
                    status(
                        &herdr,
                        &ledger,
                        &not_paused(),
                        None,
                        Options { all, strays },
                        format,
                        None,
                        &no_watches(),
                        &HerdsAway::default(),
                        None,
                    )
                    .unwrap();
                    assert_eq!(herdr.mutations(), 0);
                    assert_eq!(ledger.0, before);
                }
            }
        }
    }

    /// A member of the repo at `repo` checked out at `worktree`.
    fn checkout(name: &str, repo: &Path, worktree: &Path) -> AgentRecord {
        let mut e = entry(name, None, "x");
        e.repo = repo.to_path_buf();
        e.worktree = Some(worktree.to_path_buf());
        e
    }

    #[test]
    fn shows_the_branch_a_members_clone_has_checked_out() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let mut e = entry("a", None, "x");
        e.repo = repo;
        e.worktree = Some(clone);

        assert_eq!(Branches::default().of(&e).as_deref(), Some("feat/x"));
    }

    #[test]
    fn shows_the_checked_out_branch_or_detached() {
        use crate::worktree::testing::{git_in, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let linked = root.path().join("proj/worktrees/feat-x");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/x",
                linked.to_str().unwrap(),
            ],
        );
        let branch = |record: &AgentRecord| Branches::default().of(record);
        let on_branch = checkout("a", &repo, &repo);
        assert_eq!(branch(&on_branch).as_deref(), Some("main"));
        assert_eq!(
            branch(&checkout("b", &repo, &linked)).as_deref(),
            Some("feat/x")
        );

        git_in(&repo, &["checkout", "--quiet", "--detach"]);
        assert_eq!(branch(&on_branch).as_deref(), Some("detached"));
        assert_eq!(branch(&entry("c", None, "missing")), None);
    }

    #[test]
    fn a_config_worktree_a_lead_could_have_set_is_never_read_so_branches_still_show() {
        use crate::worktree::testing::{git_in, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let linked = linked_worktree(&repo, &root.path().join("proj/worktrees/feat-x"));
        git_in(&repo, &["config", "extensions.worktreeConfig", "true"]);
        std::fs::write(
            repo.join(".git/worktrees/feat-x/config.worktree"),
            "[core]\n\tfsmonitor = true\n",
        )
        .unwrap();
        let mut ledger = MemLedger::default();
        for e in [
            checkout("lh-1", &repo, &repo),
            checkout("lh-2", &repo, &linked),
        ] {
            ledger.0.insert(e.name.clone(), e);
        }
        let herdr = FakeHerdr::new(&[("w1", "main")]);

        let read = read(
            &herdr,
            &ledger,
            &not_paused(),
            Options::default(),
            None,
            None,
        )
        .unwrap();

        assert_eq!(read.problem, None);
        let branches: Vec<_> = read
            .view
            .ungrouped
            .iter()
            .map(|m| (m.name.as_str(), m.branch.as_deref()))
            .collect();
        assert_eq!(branches, [("lh-1", Some("main")), ("lh-2", Some("feat/x"))]);
    }

    /// A linked worktree of `repo` at `at`, on a new branch `feat/x`.
    fn linked_worktree(repo: &Path, at: &Path) -> std::path::PathBuf {
        crate::worktree::testing::git_in(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/x",
                at.to_str().unwrap(),
            ],
        );
        at.to_path_buf()
    }

    #[test]
    fn a_head_file_naming_what_git_would_refuse_as_a_branch_shows_no_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        for head in [
            "ref: refs/heads/*",
            "ref: refs/heads/a\x1b[31mb",
            "ref: refs/heads/a b",
            "ref: refs/heads/a..b",
            "ref: refs/heads/a.lock",
            "ref: refs/remotes/origin/main",
            "not a ref",
        ] {
            std::fs::write(clone.join(".git/HEAD"), format!("{head}\n")).unwrap();
            let branches = Branches::default();

            assert_eq!(
                branches.of(&checkout("lh-1", &repo, &clone)),
                None,
                "{head}"
            );
            assert_eq!(branches.into_refusals().len(), 1, "{head}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_member_clone_whose_dot_git_is_a_fifo_shows_no_branch_without_blocking() {
        use crate::worktree::testing::{git_in, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["config", "extensions.worktreeConfig", "true"]);
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let dot_git = clone.join(".git");
        std::fs::remove_dir_all(&dot_git).unwrap();
        make_fifo(&dot_git);

        assert_shows_no_branch_without_blocking(checkout("lh-1", &repo, &clone));
    }

    #[test]
    fn a_reftable_checkout_shows_its_branch_as_it_moves() {
        use crate::worktree::testing::git_in;
        for object_format in ["sha1", "sha256"] {
            let root = tempfile::tempdir().unwrap();
            let Some(repo) = reftable_repo(root.path(), object_format) else {
                return;
            };
            let linked = linked_worktree(&repo, &root.path().join("linked"));
            let branch = |dir: &Path| {
                let branches = Branches::default();
                let branch = branches.of(&checkout("lh-1", &repo, dir));
                assert_eq!(branches.into_refusals(), Vec::<String>::new());
                branch
            };

            assert_eq!(branch(&repo).as_deref(), Some("main"));
            assert_eq!(branch(&linked).as_deref(), Some("feat/x"));

            git_in(&repo, &["checkout", "--quiet", "-b", "fix/y"]);
            assert_eq!(branch(&repo).as_deref(), Some("fix/y"));

            git_in(&repo, &["checkout", "--quiet", "--detach"]);
            assert_eq!(branch(&repo).as_deref(), Some("detached"));
        }
    }

    #[test]
    fn a_reftable_checkout_is_read_again_only_when_its_tables_change() {
        let root = tempfile::tempdir().unwrap();
        let Some(repo) = reftable_repo(root.path(), "sha1") else {
            return;
        };
        let branch = || Branches::default().of(&checkout("lh-1", &repo, &repo));
        assert_eq!(branch().as_deref(), Some("main"));

        // Tables git can't read, which look unchanged until they are opened.
        let mut blanked = vec![];
        for table in reftable_tables(&repo) {
            let meta = table.metadata().unwrap();
            let modified = meta.modified().unwrap();
            std::fs::write(&table, vec![0; meta.len() as usize]).unwrap();
            let file = std::fs::File::options().write(true).open(&table).unwrap();
            file.set_modified(modified).unwrap();
            blanked.push((file, modified));
        }
        assert_eq!(branch().as_deref(), Some("main"));

        for (file, modified) in blanked {
            let later = modified + std::time::Duration::from_secs(10);
            file.set_modified(later).unwrap();
        }
        assert_eq!(branch(), None);
    }

    #[test]
    fn a_reftable_checkout_with_too_many_bytes_of_refs_shows_no_branch() {
        let root = tempfile::tempdir().unwrap();
        let Some(repo) = reftable_repo(root.path(), "sha1") else {
            return;
        };
        let table = reftable_tables(&repo).remove(0);
        let file = std::fs::File::options().write(true).open(table).unwrap();
        file.set_len((32 << 20) + 1).unwrap();
        let branches = Branches::default();

        assert_eq!(branches.of(&checkout("lh-1", &repo, &repo)), None);
        let refusals = branches.into_refusals();
        assert!(refusals[0].contains("bytes of refs"), "{refusals:?}");
    }

    /// The tables `repo`'s refs are in, oldest first.
    fn reftable_tables(repo: &Path) -> Vec<std::path::PathBuf> {
        let dir = repo.join(".git/reftable");
        let list = std::fs::read_to_string(dir.join("tables.list")).unwrap();
        list.lines().map(|name| dir.join(name)).collect()
    }

    #[test]
    fn a_reftable_checkout_with_no_head_in_its_tables_shows_no_branch() {
        let root = tempfile::tempdir().unwrap();
        let Some(repo) = reftable_repo(root.path(), "sha1") else {
            return;
        };
        std::fs::write(repo.join(".git/reftable/tables.list"), "").unwrap();
        let branches = Branches::default();

        assert_eq!(branches.of(&checkout("lh-1", &repo, &repo)), None);
        assert_eq!(branches.into_refusals().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_reftable_checkout_with_a_fifo_for_a_ref_file_shows_no_branch_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let Some(repo) = reftable_repo(root.path(), "sha1") else {
            return;
        };
        let tables = repo.join(".git/reftable");
        let list = tables.join("tables.list");
        let first = std::fs::read_to_string(&list).unwrap();
        for file in [tables.join(first.lines().next().unwrap()), list] {
            std::fs::remove_file(&file).unwrap();
            make_fifo(&file);

            assert_shows_no_branch_without_blocking(checkout("lh-1", &repo, &repo));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_reftable_checkout_whose_config_is_a_fifo_shows_its_branch_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let Some(repo) = reftable_repo(root.path(), "sha1") else {
            return;
        };
        let config = repo.join(".git/config");
        std::fs::remove_file(&config).unwrap();
        make_fifo(&config);

        let (branch, refusals) = branch_without_blocking(checkout("lh-1", &repo, &repo));

        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(refusals, Vec::<String>::new());
    }

    #[cfg(unix)]
    const REFTABLE_TESTS: [&str; 6] = [
        "status::tests::a_reftable_checkout_shows_its_branch_as_it_moves",
        "status::tests::a_reftable_checkout_is_read_again_only_when_its_tables_change",
        "status::tests::a_reftable_checkout_with_too_many_bytes_of_refs_shows_no_branch",
        "status::tests::a_reftable_checkout_with_no_head_in_its_tables_shows_no_branch",
        "status::tests::a_reftable_checkout_with_a_fifo_for_a_ref_file_shows_no_branch_without_blocking",
        "status::tests::a_reftable_checkout_whose_config_is_a_fifo_shows_its_branch_without_blocking",
    ];

    /// What git 2.43 says to `git init --ref-format=reftable`, before its usage.
    #[cfg(unix)]
    const UNKNOWN_REF_FORMAT: &str = "error: unknown option `ref-format=reftable'";

    /// Runs `test` alone, with `CI` as given and a git that fails every
    /// command as it does on bad usage, saying `says`.
    #[cfg(unix)]
    fn run_with_failing_git(test: &str, says: &str, ci: Option<&str>) -> std::process::Output {
        let bin = tempfile::tempdir().unwrap();
        let script = format!("#!/bin/sh\ncat >&2 <<'END'\n{says}\nEND\nexit 129\n");
        crate::test_fakes::executable(&bin.path().join("git"), &script);
        let path = std::env::join_paths([bin.path(), Path::new("/usr/bin"), Path::new("/bin")]);
        let mut run = std::process::Command::new(std::env::current_exe().unwrap());
        run.args(["--exact", test])
            .env("PATH", path.unwrap())
            .env_remove("CI");
        if let Some(ci) = ci {
            run.env("CI", ci);
        }
        run.output().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn with_a_git_too_old_for_reftable_the_reftable_tests_say_they_were_skipped() {
        for test in REFTABLE_TESTS {
            let out = run_with_failing_git(test, UNKNOWN_REF_FORMAT, None);

            assert!(out.status.success(), "{out:?}");
            let ran = String::from_utf8_lossy(&out.stdout);
            assert!(ran.contains("1 passed"), "{out:?}");
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(
                said.contains("skipped: git can't make a reftable repo: error: unknown option"),
                "{out:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_ci_a_git_too_old_for_reftable_fails_the_reftable_tests() {
        for test in REFTABLE_TESTS {
            let out = run_with_failing_git(test, UNKNOWN_REF_FORMAT, Some("true"));

            assert!(!out.status.success(), "{out:?}");
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(said.contains("git can't make a reftable repo"), "{out:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn any_other_git_init_failure_fails_the_reftable_tests() {
        // A newer git's usage names the option too.
        let other =
            "error: unknown option `object-format=sha1'\nusage: git init [--ref-format=<format>]";
        for test in REFTABLE_TESTS {
            let out = run_with_failing_git(test, other, None);

            assert!(!out.status.success(), "{out:?}");
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(said.contains("git init: error: unknown option"), "{out:?}");
        }
    }

    /// A repo on `main` with one commit, its refs in the reftable format, or
    /// `None`, saying the test is skipped, when git is too old to make one.
    /// CI must have a git that can.
    fn reftable_repo(root: &Path, object_format: &str) -> Option<std::path::PathBuf> {
        use std::io::Write;
        let repo = root.join("reftable");
        std::fs::create_dir(&repo).unwrap();
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init", "--quiet", "-b", "main", "--ref-format=reftable"])
            .arg(format!("--object-format={object_format}"))
            // Keeps the message matched below in English.
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&init.stderr);
        if said.contains("unknown option `ref-format") {
            let reason = format!(
                "git can't make a reftable repo: {}",
                said.lines().next().unwrap()
            );
            assert!(std::env::var_os("CI").is_none(), "{reason}");
            // `eprintln!` would be captured, and a passing test's captured output is never shown.
            let mut stderr = std::io::stderr();
            writeln!(stderr, "skipped: {reason}").unwrap();
            return None;
        }
        assert!(init.status.success(), "git init: {said}");
        crate::worktree::testing::commit(&repo, "one");
        Some(repo)
    }

    #[cfg(unix)]
    #[test]
    fn a_member_clone_whose_head_is_a_fifo_shows_no_branch_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let head = clone.join(".git/HEAD");
        std::fs::remove_file(&head).unwrap();
        make_fifo(&head);

        assert_shows_no_branch_without_blocking(checkout("lh-1", &repo, &clone));
    }

    #[cfg(unix)]
    #[test]
    fn a_member_clone_whose_config_worktree_is_a_fifo_shows_its_branch_without_blocking() {
        use crate::worktree::testing::{git_in, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["config", "extensions.worktreeConfig", "true"]);
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        make_fifo(&clone.join(".git/config.worktree"));

        let (branch, refusals) = branch_without_blocking(checkout("lh-1", &repo, &clone));

        assert_eq!(branch.as_deref(), Some("feat/x"));
        assert_eq!(refusals, Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_member_clone_whose_dot_git_leads_to_a_fifo_head_shows_no_branch_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let moved = clone.join("moved");
        std::fs::rename(clone.join(".git"), &moved).unwrap();
        std::fs::remove_file(moved.join("HEAD")).unwrap();
        make_fifo(&moved.join("HEAD"));

        std::fs::write(clone.join(".git"), "gitdir: moved\n").unwrap();
        assert_shows_no_branch_without_blocking(checkout("lh-1", &repo, &clone));

        std::fs::remove_file(clone.join(".git")).unwrap();
        std::os::unix::fs::symlink(&moved, clone.join(".git")).unwrap();
        assert_shows_no_branch_without_blocking(checkout("lh-1", &repo, &clone));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_worktree_whose_head_is_a_fifo_shows_no_branch_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let linked = linked_worktree(&repo, &root.path().join("proj/worktrees/feat-x"));
        let head = repo.join(".git/worktrees/feat-x/HEAD");
        std::fs::remove_file(&head).unwrap();
        make_fifo(&head);

        assert_shows_no_branch_without_blocking(checkout("lh-1", &repo, &linked));
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    }

    /// `record`'s branch is unknown and its refusal names it.
    fn assert_shows_no_branch_without_blocking(record: AgentRecord) {
        let (branch, refusals) = branch_without_blocking(record);

        assert_eq!(branch, None);
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(refusals[0].contains("lh-1"), "{refusals:?}");
    }

    /// `record`'s branch and the refusals its lookup made, failing the test
    /// rather than hanging when the lookup blocks.
    fn branch_without_blocking(record: AgentRecord) -> (Option<String>, Vec<String>) {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let branches = Branches::default();
            let branch = branches.of(&record);
            send.send((branch, branches.into_refusals()))
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("blocked on a FIFO in .git")
    }

    #[test]
    fn an_entry_without_a_worktree_shows_no_branch_or_worktree_not_the_repos() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let mut ledger = MemLedger::default();
        let mut e = entry("lh-1", None, "unused");
        e.repo = repo;
        e.worktree = None;
        ledger.0.insert(e.name.clone(), e);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            Some("lh-1"),
            "w1:plh-1",
            AgentStatus::Idle,
        ));
        let out = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            PLAIN,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            out.stdout.lines().nth(1),
            Some("  lh-1  idle  -  -  w1:tlh-1/w1:plh-1")
        );
        let json = status(
            &herdr,
            &ledger,
            &not_paused(),
            None,
            Options::default(),
            Format::Json,
            None,
            &no_watches(),
            &HerdsAway::default(),
            None,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        let member = &json["ungrouped"][0];
        assert_eq!(
            (&member["branch"], &member["worktree"]),
            (&serde_json::Value::Null, &serde_json::Value::Null)
        );
    }

    #[test]
    fn read_statuses_skips_the_branch_lookup() {
        let root = tempfile::tempdir().unwrap();
        let mut ledger = MemLedger::default();
        let mut e = entry("lh-1", None, "unused");
        e.repo = crate::worktree::testing::repo_with_origin(root.path());
        e.worktree = Some(e.repo.clone());
        ledger.0.insert(e.name.clone(), e);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            Some("lh-1"),
            "w1:plh-1",
            AgentStatus::Working,
        ));
        let member = |read: Read| read.view.ungrouped[0].clone();

        let full = member(
            read(
                &herdr,
                &ledger,
                &not_paused(),
                Options::default(),
                None,
                None,
            )
            .unwrap(),
        );
        let statuses = member(read_statuses(&herdr, &ledger, Options::default()).unwrap());

        assert_eq!(full.branch.as_deref(), Some("main"));
        assert_eq!(statuses.branch, None);
        assert_eq!(statuses.status, AgentStatus::Working);
    }

    /// Whether `grill`, recorded in session `new`, reads gone and whether its
    /// session reads mismatched, while herdr lists its agent under `listed`,
    /// Claude having continued `old` in `new`.
    fn gone_and_mismatched_listed_under(listed: &str) -> (bool, bool) {
        let mut ledger = MemLedger::default();
        let mut e = entry("grill", None, "grill");
        e.session_id = Some("new".into());
        ledger.0.insert(e.name.clone(), e);
        let mut live = agent(Some("grill"), "w1:pgrill", AgentStatus::Idle);
        live.session_id = Some(listed.into());
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(live)
            .with_continuation("old", "new");
        let read = read_statuses(&herdr, &ledger, Options::default()).unwrap();
        let member = &read.view.ungrouped[0];
        (member.gone, member.session_mismatch)
    }

    #[test]
    fn a_member_whose_session_continued_from_the_one_herdr_lists_is_live() {
        assert_eq!(gone_and_mismatched_listed_under("old"), (false, false));
    }

    #[test]
    fn a_member_whose_pane_runs_an_unrelated_session_is_live_with_its_session_mismatched() {
        assert_eq!(gone_and_mismatched_listed_under("other"), (false, true));
    }

    fn herd_file_status(
        herdr: &FakeHerdr,
        ledger: &MemLedger,
        dir: &Path,
        herd_file: &str,
    ) -> Output {
        let config = tempfile::tempdir().unwrap();
        std::fs::create_dir(config.path().join("herds")).unwrap();
        std::fs::write(config.path().join("herds/prs.toml"), herd_file).unwrap();
        let paths = Paths::under(config.path());
        let queues = Queues {
            paths: &paths,
            timeout: Duration::from_secs(5),
        };
        let mailboxes = Subagents {
            mailboxes: &FileMailboxes::at(dir),
            now: humantime::parse_rfc3339("2026-11-25T12:00:00Z").unwrap(),
        };
        status(
            herdr,
            ledger,
            &not_paused(),
            Some(&queues),
            Options::default(),
            PLAIN,
            Some(&mailboxes),
            &WatchLocks::in_dir(dir),
            &crate::away::HerdsAway::default(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn a_herd_whose_repo_is_a_member_clone_shows_why_its_tasks_cant_be_counted_beside_the_others() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let herds = root.path().join("config/herds");
        std::fs::create_dir_all(&herds).unwrap();
        for (herd, repo) in [("cloned", &clone), ("plain", &repo)] {
            let file = format!(
                "repo = {:?}\n[template.t]\nparams = [\"n\"]\nname = \"zz-{{n}}\"\nprompt = \"go\"\n\
                 [queue]\ntemplate = \"t\"\nsource = \"touch ran-source; echo 2\"\n\
                 backlog = \"touch ran-backlog; echo 7\"\nmax = 2\n",
                repo.display().to_string()
            );
            std::fs::write(herds.join(format!("{herd}.toml")), file).unwrap();
        }
        let paths = Paths::under(&root.path().join("config"));
        let queues = Queues {
            paths: &paths,
            timeout: Duration::from_secs(20),
        };
        let mut shown = vec![];

        add_tasks(&mut shown, &queues, &MemLedger::default(), None);

        let tasks = |i: usize| {
            let herd: &Herd = &shown[i];
            (herd.name.as_str(), herd.tasks.0.clone().unwrap())
        };
        let why = format!(
            "repo: {} is a member's clone, not a main checkout",
            clone.display()
        );
        let refused = Tasks {
            claimable: Err(why.clone()),
            unready: Err(why),
        };
        let counted = Tasks {
            claimable: Ok(1),
            unready: Ok(1),
        };
        assert_eq!(
            [tasks(0), tasks(1)],
            [("cloned", refused), ("plain", counted)]
        );
        for ran in ["ran-source", "ran-backlog"] {
            assert!(!clone.join(ran).exists(), "{ran} in the clone");
            assert!(
                repo.join(ran).exists(),
                "{ran} not in the other herd's repo"
            );
        }
    }

    fn two_members_waiting_on_their_lead(dir: &Path) -> FakeHerdr {
        started_then_done(dir, "zpr-1");
        started_then_done(dir, "zpr-2");
        FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Idle))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Done))
    }

    /// Asks as `name`, a mark letting a prompt in its pane answer.
    fn ask(dir: &Path, name: &str, at: &str, text: &str) {
        post(dir, name, at, Body::Question { text: text.into() });
        let pane = format!("w1:p{name}");
        crate::awaiting::mark(&FileMailboxes::at(dir), &pane, name).unwrap();
    }

    /// `status`'s row of `name`, as [`status_text`] reads it.
    fn row_of(herdr: &FakeHerdr, dir: &Path, name: &str) -> String {
        let text = status_text(herdr, &ledger(), dir);
        let row = text.lines().find(|l| l.contains(&format!("  {name}  ")));
        row.unwrap_or_else(|| panic!("{name}: {text}")).to_string()
    }

    fn with_zpr_1(status: AgentStatus) -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", status))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Done))
    }

    #[test]
    fn a_stopped_worker_shows_blocked_on_its_question_until_it_is_answered() {
        for status in [AgentStatus::Idle, AgentStatus::Done] {
            let mailboxes = tempfile::tempdir().unwrap();
            let m = mailboxes.path();
            let herdr = with_zpr_1(status);
            ask(m, "zpr-1", "2026-11-25T11:18:00Z", "which DB?");

            let row = row_of(&herdr, m, "zpr-1");
            assert!(row.contains("  blocked, question waiting 42m  "), "{row}");

            post(m, "zpr-1", "2026-11-25T11:30:00Z", Body::Answered {});
            let row = row_of(&herdr, m, "zpr-1");
            assert!(row.contains(&format!("  {}  ", status.as_str())), "{row}");
        }
    }

    #[test]
    fn a_workers_question_from_before_its_answers_were_recorded_never_comes_back() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let old = crate::report::Entry {
            at: "2026-11-25T08:00:00Z".into(),
            answerable: false,
            body: Body::Question {
                text: "which OS?".into(),
            },
        };
        FileMailboxes::at(m).append("zpr-1", &old).unwrap();
        let done = Body::Done { text: "PR".into() };
        post(m, "zpr-1", "2026-11-25T09:00:00Z", done);
        ask(m, "zpr-1", "2026-11-25T11:18:00Z", "which DB?");

        let row = row_of(&with_zpr_1(AgentStatus::Idle), m, "zpr-1");
        assert!(row.contains("  blocked, question waiting 42m  "), "{row}");
    }

    #[test]
    fn a_member_still_working_or_at_a_dialog_keeps_its_own_status_beside_its_question() {
        for status in [AgentStatus::Working, AgentStatus::Blocked] {
            let mailboxes = tempfile::tempdir().unwrap();
            let m = mailboxes.path();
            ask(m, "zpr-1", "2026-11-25T11:18:00Z", "which DB?");
            let row = row_of(&with_zpr_1(status), m, "zpr-1");
            let shown = format!("  {}, question waiting 42m  ", status.as_str());
            assert!(row.contains(&shown), "{row}");
        }
    }

    #[test]
    fn an_ungrouped_member_shows_blocked_on_its_question_too() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            Some("lh-42"),
            "w1:plh-42",
            AgentStatus::Idle,
        ));
        ask(m, "lh-42", "2026-11-25T11:18:00Z", "which DB?");
        let row = row_of(&herdr, m, "lh-42");
        assert!(row.contains("  blocked, question waiting 42m  "), "{row}");
    }

    #[test]
    fn a_member_blocked_on_a_question_sorts_first_and_json_keeps_herdrs_status() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Done))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Idle));
        ask(m, "zpr-2", "2026-11-25T11:18:00Z", "which DB?");

        let json = status_as(&herdr, &ledger(), m, Format::Json);

        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        let first = &json["herds"][0]["members"][0];
        assert_eq!(first["name"], "zpr-2");
        assert_eq!(first["status"], "idle");
        assert_eq!(
            first["waiting"],
            serde_json::json!({"kind": "question", "minutes": 42})
        );
    }

    #[test]
    fn a_done_member_blocked_on_a_question_still_counts_as_waiting_on_its_lead() {
        let mailboxes = tempfile::tempdir().unwrap();
        let m = mailboxes.path();
        let herdr = two_members_waiting_on_their_lead(m);
        ask(m, "zpr-1", "2026-11-25T09:30:00Z", "which DB?");
        started_then_done(m, "zpr-1");
        ask(m, "zpr-2", "2026-11-25T10:30:00Z", "which DB?");
        post(
            m,
            "zpr-2",
            "2026-11-25T11:00:00Z",
            Body::Done { text: "PR".into() },
        );

        let text = status_text(&herdr, &ledger(), m);

        let header = "prs  waiting on lead: 2, oldest 60m  lead saturated";
        assert!(text.lines().any(|l| l == header), "{text}");
        let row = row_of(&herdr, m, "zpr-2");
        assert!(row.contains("  blocked, question waiting 90m  "), "{row}");
        let row = row_of(&herdr, m, "zpr-1");
        assert!(row.contains("  in review  "), "{row}");
    }

    #[test]
    fn a_herds_header_counts_the_members_waiting_on_its_lead_and_flags_saturation() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = two_members_waiting_on_their_lead(mailboxes.path());
        let text = status_text(&herdr, &ledger(), mailboxes.path());
        assert!(
            text.lines()
                .any(|l| l == "prs  waiting on lead: 2, oldest 60m  lead saturated"),
            "{text}"
        );
    }

    #[test]
    fn json_carries_each_herds_wait_on_its_lead_and_saturation() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = two_members_waiting_on_their_lead(mailboxes.path());
        let json = status_as(&herdr, &ledger(), mailboxes.path(), Format::Json);
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        let prs = json["herds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["name"] == "prs")
            .unwrap();
        assert_eq!(
            prs["lead_wait"],
            serde_json::json!({"waiting": 2, "oldest_minutes": 60, "saturated": true}),
            "{json}"
        );
    }

    #[test]
    fn a_herd_with_no_member_waiting_on_its_lead_shows_no_wait() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("zpr-1"), "w1:pzpr-1", AgentStatus::Idle))
            .with_raw_agent(agent(Some("zpr-2"), "w1:pzpr-2", AgentStatus::Working));
        let text = status_text(&herdr, &ledger(), mailboxes.path());
        assert!(!text.contains("waiting on lead"), "{text}");
    }

    #[test]
    fn max_waiting_saturates_only_at_that_many_waiting_members() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = two_members_waiting_on_their_lead(mailboxes.path());
        let herd = |max| {
            format!("repo = \"/r\"\n[queue]\nsource = \"echo 1\"\nmax = 3\nmax_waiting = {max}\n")
        };

        let below = herd_file_status(&herdr, &ledger(), mailboxes.path(), &herd(3)).stdout;
        assert!(
            below.contains("prs  waiting on lead: 2, oldest 60m\n"),
            "{below}"
        );

        let at = herd_file_status(&herdr, &ledger(), mailboxes.path(), &herd(2)).stdout;
        assert!(
            at.contains("waiting on lead: 2, oldest 60m  lead saturated"),
            "{at}"
        );
    }

    #[test]
    fn an_unreadable_max_waiting_warns_and_falls_back_to_unset() {
        let mailboxes = tempfile::tempdir().unwrap();
        let herdr = two_members_waiting_on_their_lead(mailboxes.path());
        let herd = "repo = \"/r\"\n[queue]\nsource = \"echo 1\"\nmax = 3\nmax_waiting = 0\n";
        let out = herd_file_status(&herdr, &ledger(), mailboxes.path(), herd);
        let warning = "warning: prs's max_waiting is unreadable, saturating as if unset: ";
        assert!(out.stderr.contains(warning), "{}", out.stderr);
        assert!(
            out.stdout
                .contains("waiting on lead: 2, oldest 60m  lead saturated"),
            "{}",
            out.stdout
        );
    }

    /// A config and state root whose herds `cards` and `zoo` are the default
    /// shepherd's and `caelumwise` is `shepherd-caelum`'s.
    fn two_shepherds() -> tempfile::TempDir {
        let root = root();
        for (herd, text) in [
            ("caelumwise", "repo = \"/c\"\nshepherd = \"caelum\"\n"),
            ("cards", "repo = \"/r\"\n"),
            ("zoo", "repo = \"/z\"\n"),
        ] {
            write_herd(root.path(), herd, text);
        }
        root
    }

    fn write_herd(root: &Path, herd: &str, text: &str) {
        std::fs::write(root.join(format!("herds/{herd}.toml")), text).unwrap();
    }

    fn with_shepherds(root: &Path, herdr: &FakeHerdr, options: Options, format: Format) -> Output {
        let procs = crate::process::FakeProcs::default();
        shepherds_among(root, herdr, options, format, Some(&procs))
    }

    /// `status` of [`ledger`] with the shepherds of `root`'s herd files,
    /// checked by `procs`, or with `None` on a machine that can't check them.
    fn shepherds_among(
        root: &Path,
        herdr: &FakeHerdr,
        options: Options,
        format: Format,
        procs: Option<&dyn crate::process::Procs>,
    ) -> Output {
        let authority = crate::authority::EmbeddedAuthority::at(root);
        let paths = Paths::under(root);
        status(
            herdr,
            &ledger(),
            &not_paused(),
            None,
            options,
            format,
            None,
            &no_watches(),
            &HerdsAway::default(),
            Some(&Shepherds {
                herds: Some(&*paths.definitions),
                followed: &Default::default(),
                checks: procs.map(|procs| crate::shepherds::Checks {
                    record: crate::authority::Authority::shepherd(&authority),
                    procs,
                }),
            }),
        )
        .unwrap()
    }

    fn default_shepherd_live() -> FakeHerdr {
        herdr().with_raw_agent(agent(Some("shepherd"), "w4:p12", AgentStatus::Working))
    }

    /// The shepherds' section, its header left out.
    fn shepherd_rows(out: &Output) -> Vec<&str> {
        let mut lines = out.stdout.lines();
        assert_eq!(lines.next(), Some("shepherds"), "{}", out.stdout);
        lines.take_while(|l| l.starts_with("  ")).collect()
    }

    #[test]
    fn each_herd_files_shepherd_has_a_row_above_the_herds_the_default_first() {
        let root = two_shepherds();

        let out = with_shepherds(
            root.path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
        );

        assert!(
            out.stdout.starts_with(
                "shepherds\n\
                 \x20 shepherd         working   2 herds  w4:p12\n\
                 \x20 shepherd-caelum  not live  1 herd\n\
                 prs\n"
            ),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn with_no_herd_files_there_is_no_shepherds_section() {
        let out = with_shepherds(
            root().path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
        );
        assert!(out.stdout.starts_with("prs\n"), "{}", out.stdout);
    }

    #[test]
    fn a_shepherd_that_cant_be_checked_reads_unknown() {
        let root = two_shepherds();
        let mut unreachable = default_shepherd_live();
        unreachable.unreachable = true;
        let mut malformed = default_shepherd_live();
        malformed.malformed_agents = true;
        let procs = crate::process::FakeProcs::default();
        for (herdr, procs) in [
            (unreachable, Some(&procs as &dyn crate::process::Procs)),
            (malformed, Some(&procs)),
            (default_shepherd_live(), None),
        ] {
            let out = shepherds_among(root.path(), &herdr, Options::default(), PLAIN, procs);
            assert_eq!(
                shepherd_rows(&out),
                [
                    "  shepherd         unknown  2 herds",
                    "  shepherd-caelum  unknown  1 herd"
                ]
            );
        }
    }

    #[test]
    fn a_listed_live_shepherd_is_no_stray_and_no_member() {
        let root = two_shepherds();
        let listing = Options {
            strays: true,
            ..Options::default()
        };

        let count = with_shepherds(
            root.path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
        );
        let listed = with_shepherds(root.path(), &default_shepherd_live(), listing, Format::Json);

        assert!(count.stdout.contains("\n+1 stray "), "{}", count.stdout);
        let json: serde_json::Value = serde_json::from_str(&listed.stdout).unwrap();
        assert_eq!(json["strays"]["count"], 1);
        assert_eq!(json["strays"]["agents"][0]["pane"], "w2:p7");
        assert_eq!(json["herds"][0]["members"].as_array().unwrap().len(), 2);
        assert_eq!(json["ungrouped"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_live_shepherd_no_readable_herd_file_names_stays_a_stray() {
        let out = with_shepherds(
            root().path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
        );
        assert!(out.stdout.contains("\n+2 strays "), "{}", out.stdout);
    }

    #[test]
    fn json_lists_the_shepherds_under_a_key_of_their_own() {
        let root = two_shepherds();

        let out = with_shepherds(
            root.path(),
            &default_shepherd_live(),
            Options::default(),
            Format::Json,
        );

        let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(
            json["shepherds"],
            serde_json::json!([
                {
                    "name": "shepherd", "state": "live", "status": "working",
                    "pane": "w4:p12", "herds": ["cards", "zoo"]
                },
                {"name": "shepherd-caelum", "state": "not_live", "herds": ["caelumwise"]}
            ])
        );
    }

    #[test]
    fn an_unreadable_herd_file_costs_only_its_herd() {
        let root = two_shepherds();
        write_herd(root.path(), "zoo", "not toml");
        write_herd(root.path(), "yak", "repo = \"/y\"\nshepherd = 3\n");

        let out = with_shepherds(
            root.path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
        );

        assert_eq!(
            shepherd_rows(&out),
            [
                "  shepherd         working   1 herd  w4:p12",
                "  shepherd-caelum  not live  1 herd"
            ]
        );
    }

    #[test]
    fn an_unreadable_shepherd_record_costs_only_its_row() {
        let root = two_shepherds();
        std::fs::write(root.path().join("shepherd-caelum.json"), "not json").unwrap();

        let out = with_shepherds(
            root.path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
        );

        assert_eq!(
            shepherd_rows(&out),
            [
                "  shepherd         working  2 herds  w4:p12",
                "  shepherd-caelum  unknown  1 herd"
            ]
        );
        assert!(out.stdout.contains("\nprs\n"), "{}", out.stdout);
    }

    const RECORDED: crate::ledger::Process = crate::ledger::Process {
        pid: 30,
        start: 300,
    };
    const RECORDED_SHELL: crate::ledger::Process = crate::ledger::Process {
        pid: 20,
        start: 200,
    };

    fn running(process: crate::ledger::Process) -> crate::process::FakeProcs {
        let mut procs = crate::process::FakeProcs::default();
        procs.add(process.pid, "/bin/bash", 1, process.start);
        procs
    }

    /// Records shepherd `name` in `pane` of the herdr at `socket`.
    fn record_shepherd(root: &Path, name: &str, pane: &str, socket: &Path) {
        let authority = crate::authority::EmbeddedAuthority::at(root);
        let place = crate::shepherd_resume::Place {
            pane: pane.into(),
            socket: socket.into(),
            process: RECORDED,
        };
        crate::authority::Authority::shepherd(&authority)
            .of(name)
            .record(&place, Some(RECORDED_SHELL), "s", SystemTime::now())
            .unwrap();
    }

    #[test]
    fn a_recorded_shepherd_in_another_herdr_shows_live_elsewhere() {
        let root = two_shepherds();
        record_shepherd(
            root.path(),
            "shepherd-caelum",
            "w7:p1",
            Path::new("/other.sock"),
        );
        let procs = running(RECORDED);

        let out = shepherds_among(
            root.path(),
            &default_shepherd_live(),
            Options::default(),
            PLAIN,
            Some(&procs),
        );

        assert_eq!(
            shepherd_rows(&out)[1],
            "  shepherd-caelum  live elsewhere  1 herd   w7:p1 on /other.sock"
        );
    }

    #[test]
    fn shepherds_are_read_from_the_polls_own_agent_list_whatever_their_records_say() {
        let calls = |herdr: &FakeHerdr, root: &Path| {
            let procs = running(RECORDED_SHELL);
            let before = herdr.calls();
            let out = shepherds_among(root, herdr, Options::default(), PLAIN, Some(&procs));
            (herdr.calls() - before, out)
        };
        let socket = herdr().socket().unwrap();
        let one = root();
        write_herd(one.path(), "a", "repo = \"/r\"\nshepherd = \"a\"\n");
        record_shepherd(one.path(), "shepherd-a", "w2:p7", &socket);
        let many = root();
        for name in ["a", "b", "c"] {
            let text = format!("repo = \"/r\"\nshepherd = \"{name}\"\n");
            write_herd(many.path(), name, &text);
            record_shepherd(many.path(), &format!("shepherd-{name}"), "w2:p7", &socket);
        }

        let (for_one, _) = calls(&herdr(), one.path());
        let (for_many, out) = calls(&herdr(), many.path());

        assert_eq!(for_many, for_one);
        assert_eq!(
            shepherd_rows(&out)[0],
            "  shepherd-a  unknown  1 herd",
            "only another herdr call could tell"
        );
    }
}
