//! Ledger members grouped by herd with herdr's live status. No I/O: the
//! `status` command and the TUI feed it what they read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use crate::herdr::{Agent, AgentStatus};
use crate::ledger::AgentRecord;
use crate::matching::{live_agent, mismatched_session};
use crate::pause::Pause;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Show retired entries and herds with only retired entries.
    pub all: bool,
    /// List strays, not just count them.
    pub strays: bool,
}

/// The [`Member::key`] of a followed herd's member `name`; no name has a `/`.
pub fn followed_key(name: &str) -> String {
    format!("followed/{name}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    pub name: String,
    /// When its current run was spawned (RFC 3339), its ledger `created`.
    #[serde(skip)]
    pub created: String,
    /// In a herd this machine follows, whose members may be named as its own are.
    #[serde(skip)]
    pub followed: bool,
    pub status: AgentStatus,
    /// Not retired, yet no live agent matches it.
    pub gone: bool,
    /// Live under its name in its pane, but on a session the ledger doesn't record.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub session_mismatch: bool,
    pub branch: Option<String>,
    /// The worktree's basename; `None` when the entry has no worktree.
    pub worktree: Option<String>,
    /// The worktree's full path, for the TUI's detail pane.
    #[serde(skip)]
    pub worktree_path: Option<PathBuf>,
    pub pane: String,
    pub tab: Option<String>,
    /// Its herd's lead, not a worker.
    pub lead: bool,
    /// A member the human sits in, started from an attended template.
    pub attended: bool,
    /// The person whose request started it (D278 item 6).
    pub started_by: Option<crate::ledger::StartedBy>,
    /// The machine it runs on, when that isn't this one; nothing here reads its pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// When its host disconnected, while it is; filled by the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable_since: Option<String>,
    /// Whether its host is disconnected only because its loopherd looks out of date.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub host_out_of_date: bool,
    /// Why this lead runs without its sandbox, guarded by its tool hook alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsandboxed: Option<String>,
    /// Why this lead's sandbox can't block Unix sockets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sockets_unblocked: Option<String>,
    /// The template it was spawned from, if recorded.
    pub template: Option<String>,
    /// Retired, and released so `feed` may spawn its name again.
    pub released: bool,
    /// When it was retired (RFC 3339, or `unknown` if the ledger has no time); `None` while open.
    pub retired: Option<String>,
    /// Filled by the caller, since reading them is I/O.
    pub subagents: Vec<RunningSubagent>,
    /// Minutes parked on a paused stop, once past its herd's `stalled_after`;
    /// filled by the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled: Option<u64>,
    /// Its oldest unanswered question, else a lead's oldest gate request; filled by the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Waiting>,
    /// A worker that reported done since its latest start and has stopped
    /// since; filled by the caller.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub in_review: bool,
    /// Blocked with its pane showing Claude's dialog asking to trust its
    /// folder; filled by the caller.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub trust_dialog: bool,
    /// Counted against the queue's `max` by [`crate::herd::holds_slot`].
    #[serde(skip)]
    pub holds_slot: bool,
    /// When its latest `done` report since its last start came; filled by the caller.
    #[serde(skip)]
    pub done_at: Option<SystemTime>,
}

impl Member {
    /// What tells it from every other member shown, as its name alone doesn't
    /// where a followed herd's is named as one of this machine's own.
    pub fn key(&self) -> String {
        match self.followed {
            true => followed_key(&self.name),
            false => self.name.clone(),
        }
    }

    /// Its unanswered question, if any.
    pub fn question(&self) -> Option<&Question> {
        self.waiting.as_ref()?.question.as_ref()
    }

    /// Stopped with an unanswered question, so shown as blocked. Its
    /// [`Member::status`] stays herdr's, which is what anything acting on it reads.
    pub fn blocked_on_question(&self) -> bool {
        let stopped = matches!(self.status, AgentStatus::Idle | AgentStatus::Done);
        stopped && !self.gone && self.retired.is_none() && self.question().is_some()
    }

    /// Whether it shows as blocked, by herdr's status or on a question.
    pub fn shows_blocked(&self) -> bool {
        self.status == AgentStatus::Blocked || self.blocked_on_question()
    }

    fn counts_toward_queue(&self) -> bool {
        self.holds_slot && !self.attended && !self.gone
    }

    fn waits_on_lead(&self) -> bool {
        self.counts_toward_queue() && self.in_review
    }

    fn waited(&self, now: SystemTime) -> Duration {
        self.done_at
            .and_then(|at| now.duration_since(at).ok())
            .unwrap_or_default()
    }
}

/// A herd's members waiting on its lead, and whether they saturate it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeadWait {
    pub waiting: usize,
    pub oldest: Duration,
    pub saturated: bool,
}

impl Serialize for LeadWait {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("waiting", &self.waiting)?;
        map.serialize_entry("oldest_minutes", &(self.oldest.as_secs() / 60))?;
        map.serialize_entry("saturated", &self.saturated)?;
        map.end()
    }
}

impl LeadWait {
    pub fn text(&self) -> String {
        format!(
            "waiting on lead: {}, oldest {}m",
            self.waiting,
            self.oldest.as_secs() / 60
        )
    }
}

/// The herd's members that wait on its lead. Saturated at `max_waiting` of them,
/// or, unset, when every member counted against `max` is waiting.
pub fn lead_wait(members: &[Member], max_waiting: Option<usize>, now: SystemTime) -> LeadWait {
    let counted: Vec<&Member> = members.iter().filter(|m| m.counts_toward_queue()).collect();
    let waiting: Vec<&Member> = counted
        .iter()
        .copied()
        .filter(|m| m.waits_on_lead())
        .collect();
    let saturated = match max_waiting {
        Some(max) => waiting.len() >= max,
        None => !waiting.is_empty() && waiting.len() == counted.len(),
    };
    LeadWait {
        waiting: waiting.len(),
        oldest: waiting
            .iter()
            .map(|m| m.waited(now))
            .max()
            .unwrap_or_default(),
        saturated: !waiting.is_empty() && saturated,
    }
}

/// Whether every member [`lead_wait`] counts has a known status. An unknown
/// one may be waiting, so its herd's saturation can't be told.
pub fn lead_wait_known(members: &[Member]) -> bool {
    members
        .iter()
        .filter(|m| m.counts_toward_queue())
        .all(|m| m.status != AgentStatus::Unknown)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub kind: crate::report::Kind,
    pub minutes: u64,
    /// The question waited on; `None` for a gate request.
    #[serde(skip)]
    pub question: Option<Question>,
}

/// A member's oldest unanswered question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    /// When it was asked, as [`crate::report::Entry::when`] shows it.
    pub asked: String,
    /// How many more wait behind it.
    pub more: usize,
    /// Whom it waits for: its herd's lead by name, or `you or the shepherd`.
    pub waits_for: String,
}

/// A subagent a member's Claude started and hasn't finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunningSubagent {
    pub id: String,
    #[serde(rename = "type")]
    pub agent_type: String,
    pub description: Option<String>,
    /// When it started, RFC 3339.
    pub started: String,
    /// How long it has run, as of the read.
    #[serde(skip)]
    pub age: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Herd {
    pub name: String,
    /// Filled by the caller, since reading it is I/O.
    pub paused: Option<Pause>,
    pub members: Vec<Member>,
    /// This host's members counted against its `max`, as [`crate::herd::members`] does.
    #[serde(skip)]
    pub slots: usize,
    /// Filled by the caller, since it needs the herd's file and the clock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_wait: Option<LeadWait>,
    /// Filled by the caller, since counting runs the queue's commands.
    #[serde(flatten)]
    pub tasks: QueueTasks,
    /// The steps waiting for a member's disconnected host; filled by the caller.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<HostWait>,
    /// When the fold it was read from was last synced, while the authority
    /// can't be reached; filled by the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_since: Option<String>,
    /// Its kind, on a machine with an authority; filled by the caller.
    #[serde(flatten)]
    pub sharing: Option<crate::sharing::Tag>,
}

/// A step the herd's host left for a member until its host comes back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostWait {
    pub member: String,
    pub step: String,
    pub host: String,
    /// When the host disconnected.
    pub since: String,
}

impl HostWait {
    pub fn text(&self) -> String {
        crate::away::waiting_line(&self.step, &self.member, &self.host, &self.since)
    }
}

/// A queue's task counts, set only for a herd whose queue has a `backlog`.
/// Each is the count, or why its command failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tasks {
    pub claimable: Result<usize, String>,
    pub unready: Result<usize, String>,
}

impl std::fmt::Display for Tasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = |count: &Result<usize, String>, what| match count {
            Ok(n) => format!("{n} {what}"),
            Err(e) => format!("{what} unknown ({e})"),
        };
        write!(
            f,
            "{}, {}",
            count(&self.claimable, "claimable"),
            count(&self.unready, "unready")
        )
    }
}

/// [`Tasks`] in JSON as `claimable` and `unready`, each a count or null, with
/// `claimable_error` and `unready_error` beside a failed one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueTasks(pub Option<Tasks>);

impl Serialize for QueueTasks {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (key, count) in [
            ("claimable", self.0.as_ref().map(|t| &t.claimable)),
            ("unready", self.0.as_ref().map(|t| &t.unready)),
        ] {
            map.serialize_entry(key, &count.and_then(|c| c.as_ref().ok()))?;
            if let Some(Err(e)) = count {
                map.serialize_entry(&format!("{key}_error"), e)?;
            }
        }
        map.end()
    }
}

/// A shepherd some herd file belongs to. No member, slot or stray.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Shepherd {
    /// `shepherd`, or `shepherd-<name>` for herd files naming one.
    pub name: String,
    #[serde(flatten)]
    pub state: ShepherdState,
    pub herds: Vec<String>,
    /// Whether its watch holds its lock; `None` when that can't be read.
    /// Filled by the view alone, since one read can't tell for how long.
    #[serde(skip)]
    pub watched: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ShepherdState {
    /// In this pane of this herdr.
    Live {
        status: AgentStatus,
        pane: String,
    },
    /// Its recorded Claude runs, but not in a pane of this herdr.
    Elsewhere {
        pane: String,
        socket: PathBuf,
    },
    NotLive,
    /// It couldn't be checked.
    Unknown,
}

impl Shepherd {
    /// Its pane in this herdr, while it is live there.
    pub fn pane(&self) -> Option<&str> {
        match &self.state {
            ShepherdState::Live { pane, .. } => Some(pane),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct View {
    pub herdr_reachable: bool,
    /// Filled by the caller, since reading them is I/O.
    pub shepherds: Vec<Shepherd>,
    pub herds: Vec<Herd>,
    pub ungrouped: Vec<Member>,
    /// The herds other devices publish to this machine's `serve`; filled by the caller.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosted_elsewhere: Vec<crate::away::HostedHerd>,
    /// Only with [`Options::all`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired: Option<Vec<Member>>,
    pub strays: Strays,
}

/// Live herdr agents no ledger entry matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Strays {
    /// `None` when herdr couldn't be read.
    pub count: Option<usize>,
    /// Only with [`Options::strays`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<Stray>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stray {
    pub pane: String,
    pub tab: String,
    pub status: AgentStatus,
    pub cwd: Option<PathBuf>,
    pub title: Option<String>,
}

/// `agents` is `None` when herdr couldn't be read; `here` is this machine's
/// host label, and a member hosted elsewhere is matched against none of them.
pub fn view(
    entries: &BTreeMap<String, AgentRecord>,
    agents: Option<&[Agent]>,
    here: Option<&str>,
    options: Options,
    branch: impl Fn(&AgentRecord) -> Option<String>,
) -> View {
    let mut herds: BTreeMap<&str, Vec<Member>> = BTreeMap::new();
    let mut slots: BTreeMap<&str, usize> = BTreeMap::new();
    let mut ungrouped = vec![];
    let mut retired = vec![];
    for record in entries.values() {
        let group = match &record.herd {
            Some(herd) => {
                let holds_slot_here =
                    crate::herd::holds_slot(record) && record.hosted_elsewhere(here).is_none();
                *slots.entry(herd).or_default() += usize::from(holds_slot_here);
                herds.entry(herd).or_default()
            }
            None => &mut ungrouped,
        };
        match (record.retired, options.all) {
            (false, _) => group.push(member(record, agents, here, &branch)),
            (true, true) => retired.push(member(record, agents, here, &branch)),
            (true, false) => {}
        }
    }
    View {
        herdr_reachable: agents.is_some(),
        shepherds: vec![],
        herds: herds
            .into_iter()
            .filter(|(_, members)| options.all || !members.is_empty())
            .map(|(name, members)| Herd {
                name: name.to_string(),
                paused: None,
                members: sorted(members),
                slots: slots.get(name).copied().unwrap_or(0),
                lead_wait: None,
                tasks: QueueTasks::default(),
                waiting: vec![],
                stale_since: None,
                sharing: None,
            })
            .collect(),
        ungrouped: sorted(ungrouped),
        hosted_elsewhere: vec![],
        retired: options.all.then(|| newest_retirement_first(retired)),
        strays: strays(entries, agents, here, options),
    }
}

/// Drops from `agents` those of `records`, hosted `here`, so they are no strays.
pub fn drop_agents_of(agents: &mut Vec<Agent>, records: &[AgentRecord], here: Option<&str>) {
    let theirs: BTreeSet<String> = records
        .iter()
        .filter(|r| r.hosted_elsewhere(here).is_none())
        .filter_map(|r| live_agent(r, agents).or_else(|| mismatched_session(r, agents)))
        .map(|a| a.pane_id.clone())
        .collect();
    agents.retain(|a| !theirs.contains(&a.pane_id));
}

fn strays(
    entries: &BTreeMap<String, AgentRecord>,
    agents: Option<&[Agent]>,
    here: Option<&str>,
    options: Options,
) -> Strays {
    let Some(agents) = agents else {
        return Strays {
            count: None,
            agents: None,
        };
    };
    let herded: BTreeSet<&str> = entries
        .values()
        .filter(|r| r.hosted_elsewhere(here).is_none())
        .filter_map(|r| live_agent(r, agents).or_else(|| mismatched_session(r, agents)))
        .map(|a| a.pane_id.as_str())
        .collect();
    let mut strays: Vec<Stray> = agents
        .iter()
        .filter(|a| !herded.contains(a.pane_id.as_str()))
        .map(|a| Stray {
            pane: a.pane_id.clone(),
            tab: a.tab_id.clone(),
            status: a.status,
            cwd: a.cwd.clone(),
            title: a.title.clone(),
        })
        .collect();
    strays.sort_by(|a, b| a.pane.cmp(&b.pane));
    Strays {
        count: Some(strays.len()),
        agents: options.strays.then_some(strays),
    }
}

impl View {
    /// Lists `shepherds`, whose live agents are then no strays.
    pub fn show_shepherds(&mut self, shepherds: Vec<Shepherd>) {
        self.shepherds = shepherds;
        let shown = |s: &Stray| self.shepherds.iter().any(|sh| sh.pane() == Some(&s.pane));
        let Some(strays) = &mut self.strays.agents else {
            return;
        };
        strays.retain(|s| !shown(s));
        self.strays.count = Some(strays.len());
    }
}

/// The lead, then what needs the human first.
fn sorted(mut members: Vec<Member>) -> Vec<Member> {
    sort(&mut members);
    members
}

pub(crate) fn sort(members: &mut [Member]) {
    members.sort_by_key(|m| (!m.lead, rank(m), m.name.clone()));
}

/// Entries with no readable retirement time go last.
fn newest_retirement_first(mut members: Vec<Member>) -> Vec<Member> {
    members.sort_by_cached_key(|m| {
        let at = m
            .retired
            .as_deref()
            .and_then(|at| humantime::parse_rfc3339_weak(at).ok());
        (std::cmp::Reverse(at), m.name.clone())
    });
    members
}

fn rank(member: &Member) -> u8 {
    if member.gone {
        return 5;
    }
    match member.status {
        AgentStatus::Blocked => 0,
        _ if member.blocked_on_question() => 0,
        _ if member.in_review => 1,
        AgentStatus::Done => 1,
        AgentStatus::Idle => 2,
        AgentStatus::Working => 3,
        AgentStatus::Unknown => 4,
    }
}

pub(crate) fn member(
    record: &AgentRecord,
    agents: Option<&[Agent]>,
    here: Option<&str>,
    branch: impl Fn(&AgentRecord) -> Option<String>,
) -> Member {
    let host = record.hosted_elsewhere(here);
    let agents = agents.filter(|_| host.is_none());
    let matched = agents.and_then(|a| live_agent(record, a));
    let mismatched = agents
        .filter(|_| matched.is_none())
        .and_then(|a| mismatched_session(record, a));
    let live = matched.or(mismatched);
    Member {
        name: record.name.clone(),
        created: record.created.clone(),
        followed: false,
        status: live.map_or(AgentStatus::Unknown, |a| a.status),
        gone: !record.retired && agents.is_some() && live.is_none(),
        session_mismatch: mismatched.is_some(),
        // Its worktree path is another machine's, so git can't be asked of it here.
        branch: match host {
            Some(_) => record.branch.clone(),
            None => branch(record),
        },
        worktree: record.worktree.as_ref().map(|dir| {
            dir.file_name()
                .map_or_else(|| dir.display().to_string(), |n| n.to_string_lossy().into())
        }),
        worktree_path: record.worktree.clone(),
        pane: live.map_or(&record.pane_id, |a| &a.pane_id).clone(),
        tab: live.map(|a| a.tab_id.clone()),
        lead: record.is_lead(),
        attended: record.attended.is_some(),
        started_by: record.started_by.clone(),
        host: host.map(str::to_string),
        unreachable_since: None,
        host_out_of_date: false,
        unsandboxed: record.unsandboxed.clone(),
        sockets_unblocked: record.sockets_unblocked.clone(),
        template: record.template.clone(),
        released: record.released_at.is_some(),
        retired: record.retired.then(|| {
            record
                .retired_at
                .clone()
                .unwrap_or_else(|| "unknown".into())
        }),
        subagents: vec![],
        stalled: None,
        waiting: None,
        in_review: false,
        trust_dialog: false,
        holds_slot: crate::herd::holds_slot(record),
        done_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, herd: Option<&str>) -> AgentRecord {
        let n = name.len();
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: format!("w1:p{name}"),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some(format!("sess-{name}")),
            repo: "/src/repo".into(),
            worktree: Some(format!("/src/wt/{name}").into()),
            branch: None,
            workspace: "w1".into(),
            workspace_label: Some("main".into()),
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: format!("2026-11-01T00:00:{n:02}Z"),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: herd.map(str::to_string),
            shepherd: None,
            template: herd.map(|_| "t".to_string()),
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

    fn live(name: Option<&str>, pane: &str, session: Option<&str>, status: AgentStatus) -> Agent {
        Agent {
            name: name.map(str::to_string),
            pane_id: pane.into(),
            tab_id: pane.replace(":p", ":t"),
            status,
            session_id: session.map(str::to_string),
            launch_pending: false,
            cwd: None,
            title: None,
            display_agent: None,
        }
    }

    fn named(name: &str, status: AgentStatus) -> Agent {
        live(
            Some(name),
            &format!("w1:p{name}"),
            Some(&format!("sess-{name}")),
            status,
        )
    }

    fn ledger(entries: Vec<AgentRecord>) -> BTreeMap<String, AgentRecord> {
        entries.into_iter().map(|e| (e.name.clone(), e)).collect()
    }

    fn no_branch(_: &AgentRecord) -> Option<String> {
        None
    }

    fn names(members: &[Member]) -> Vec<&str> {
        members.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn groups_herd_entries_under_their_herd_and_plain_spawns_under_ungrouped() {
        let entries = ledger(vec![
            entry("a", Some("prs")),
            entry("b", None),
            entry("c", Some("prs")),
        ]);
        let agents = ["a", "b", "c"].map(|n| named(n, AgentStatus::Idle));
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert_eq!(view.herds.len(), 1);
        assert_eq!(view.herds[0].name, "prs");
        assert_eq!(names(&view.herds[0].members), ["a", "c"]);
        assert_eq!(names(&view.ungrouped), ["b"]);
    }

    #[test]
    fn sorts_a_group_blocked_done_idle_working_unknown_then_gone_and_by_name_within_a_status() {
        let names_in_ledger = ["a", "b", "c", "d", "e", "f", "g"];
        let entries = ledger(names_in_ledger.map(|n| entry(n, Some("prs"))).to_vec());
        let agents = [
            named("a", AgentStatus::Working),
            named("b", AgentStatus::Idle),
            named("c", AgentStatus::Unknown),
            named("d", AgentStatus::Done),
            named("f", AgentStatus::Blocked),
            named("g", AgentStatus::Idle),
        ];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert_eq!(
            names(&view.herds[0].members),
            ["f", "d", "b", "g", "a", "c", "e"]
        );
        assert!(view.herds[0].members[6].gone);
    }

    #[test]
    fn orders_herds_by_name() {
        let entries = ledger(vec![entry("a", Some("zeta")), entry("b", Some("alpha"))]);
        let agents = [named("a", AgentStatus::Idle), named("b", AgentStatus::Idle)];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        let herds: Vec<_> = view.herds.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(herds, ["alpha", "zeta"]);
    }

    #[test]
    fn matches_an_unnamed_or_renamed_live_agent_by_its_recorded_pane_and_session() {
        let entries = ledger(vec![entry("a", None), entry("b", None)]);
        let agents = [
            live(None, "w1:pa", Some("sess-a"), AgentStatus::Blocked),
            live(Some("renamed"), "w1:pb", Some("sess-b"), AgentStatus::Done),
        ];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        let a = &view.ungrouped[0];
        assert_eq!(
            (a.name.as_str(), a.status, a.gone),
            ("a", AgentStatus::Blocked, false)
        );
        assert_eq!(a.tab.as_deref(), Some("w1:ta"));
        let b = &view.ungrouped[1];
        assert_eq!(
            (b.name.as_str(), b.status, b.gone),
            ("b", AgentStatus::Done, false)
        );
    }

    #[test]
    fn a_recorded_pane_running_another_session_is_not_a_match() {
        let entries = ledger(vec![entry("a", None)]);
        let agents = [live(None, "w1:pa", Some("sess-other"), AgentStatus::Idle)];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert!(view.ungrouped[0].gone);
        assert_eq!(view.ungrouped[0].tab, None);
    }

    #[test]
    fn a_name_held_by_another_session_is_not_a_match() {
        let entries = ledger(vec![entry("a", None)]);
        let agents = [live(
            Some("a"),
            "w1:p7",
            Some("sess-other"),
            AgentStatus::Idle,
        )];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert!(view.ungrouped[0].gone);
    }

    #[test]
    fn its_name_in_its_pane_on_another_session_is_live_with_the_session_mismatched() {
        let entries = ledger(vec![entry("a", None)]);
        let agents = [live(
            Some("a"),
            "w1:pa",
            Some("sess-other"),
            AgentStatus::Working,
        )];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        let a = &view.ungrouped[0];
        assert_eq!(
            (a.status, a.gone, a.session_mismatch, a.tab.as_deref()),
            (AgentStatus::Working, false, true, Some("w1:ta"))
        );
        assert_eq!(view.strays.count, Some(0));
    }

    #[test]
    fn a_retired_entrys_name_in_its_pane_on_another_session_leaves_the_agent_a_stray() {
        let mut gone_by = entry("a", None);
        gone_by.retired = true;
        let entries = ledger(vec![gone_by]);
        let agents = [live(
            Some("a"),
            "w1:pa",
            Some("sess-other"),
            AgentStatus::Working,
        )];
        let all = Options {
            all: true,
            strays: false,
        };
        let view = view(&entries, Some(&agents), None, all, no_branch);
        assert!(!view.retired.as_ref().unwrap()[0].session_mismatch);
        assert_eq!(view.strays.count, Some(1));
    }

    #[test]
    fn a_matched_session_is_not_mismatched() {
        let entries = ledger(vec![entry("a", None)]);
        let agents = [named("a", AgentStatus::Idle)];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert!(!view.ungrouped[0].session_mismatch);
    }

    #[test]
    fn a_name_match_counts_while_either_side_has_no_session_yet() {
        let mut fresh = entry("a", None);
        fresh.session_id = None;
        let entries = ledger(vec![fresh]);
        let agents = [live(
            Some("a"),
            "w1:p7",
            Some("sess-new"),
            AgentStatus::Working,
        )];
        let view = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert_eq!(view.ungrouped[0].status, AgentStatus::Working);
        assert_eq!(view.ungrouped[0].pane, "w1:p7");
    }

    fn retired(name: &str, herd: Option<&str>) -> AgentRecord {
        AgentRecord {
            retired: true,
            ..entry(name, herd)
        }
    }

    const ALL: Options = Options {
        all: true,
        strays: false,
    };

    #[test]
    fn hides_retired_entries_unless_all_shows_them_in_their_own_section() {
        let entries = ledger(vec![
            entry("a", Some("prs")),
            retired("b", Some("prs")),
            retired("c", None),
        ]);
        let agents = [named("a", AgentStatus::Idle), named("c", AgentStatus::Done)];

        let default = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert_eq!(names(&default.herds[0].members), ["a"]);
        assert!(default.ungrouped.is_empty());
        assert_eq!(default.retired, None);

        let all = view(&entries, Some(&agents), None, ALL, no_branch);
        assert_eq!(names(&all.herds[0].members), ["a"]);
        let retired = all.retired.unwrap();
        assert_eq!(names(&retired), ["b", "c"]);
        assert!(!retired[1].gone, "a retired entry is never gone");
    }

    #[test]
    fn lists_retired_entries_newest_retirement_first_then_unknown_then_by_name() {
        let retired_at = |name: &str, at: Option<&str>| AgentRecord {
            retired_at: at.map(str::to_string),
            outcome: None,
            ..retired(name, None)
        };
        let entries = ledger(vec![
            retired_at("a-unknown", None),
            retired_at("b-oldest", Some("2026-11-01T09:00:00Z")),
            retired_at("c-newest", Some("2026-11-17T08:00:00Z")),
            retired_at("d-middle", Some("2026-11-10T12:00:00Z")),
            retired_at("e-middle", Some("2026-11-10T12:00:00Z")),
        ]);
        let agents = [named("b-oldest", AgentStatus::Blocked)];

        let retired = view(&entries, Some(&agents), None, ALL, no_branch)
            .retired
            .unwrap();

        assert_eq!(
            names(&retired),
            ["c-newest", "d-middle", "e-middle", "b-oldest", "a-unknown"]
        );
    }

    #[test]
    fn looks_up_branches_only_for_entries_it_shows() {
        let entries = ledger(vec![
            entry("a", Some("prs")),
            retired("b", Some("prs")),
            retired("c", None),
        ]);
        let looked_up = std::cell::RefCell::new(vec![]);
        let counting = |r: &AgentRecord| {
            looked_up.borrow_mut().push(r.name.clone());
            None
        };

        view(&entries, Some(&[]), None, Options::default(), counting);
        assert_eq!(*looked_up.borrow(), ["a"]);

        looked_up.borrow_mut().clear();
        view(&entries, Some(&[]), None, ALL, counting);
        assert_eq!(*looked_up.borrow(), ["a", "b", "c"]);
    }

    #[test]
    fn a_member_hosted_elsewhere_shows_its_recorded_branch_without_a_lookup() {
        let away = AgentRecord {
            host: Some("laptop".into()),
            branch: Some("feat/x".into()),
            ..entry("away", Some("prs"))
        };
        let entries = ledger(vec![away, entry("home", Some("prs"))]);
        let looked_up = std::cell::RefCell::new(vec![]);
        let counting = |r: &AgentRecord| {
            looked_up.borrow_mut().push(r.name.clone());
            Some("main".to_string())
        };

        let view = view(&entries, Some(&[]), None, Options::default(), counting);

        assert_eq!(*looked_up.borrow(), ["home"]);
        let branches: Vec<_> = (view.herds[0].members.iter())
            .map(|m| (m.name.as_str(), m.branch.as_deref()))
            .collect();
        assert_eq!(branches, [("away", Some("feat/x")), ("home", Some("main"))]);
    }

    #[test]
    fn hides_a_herd_with_only_retired_entries_unless_all() {
        let entries = ledger(vec![
            entry("a", Some("live")),
            retired("c", Some("retired")),
        ]);
        let agents = [named("a", AgentStatus::Idle)];

        let default = view(&entries, Some(&agents), None, Options::default(), no_branch);
        let herds: Vec<_> = default.herds.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(herds, ["live"]);

        let all = view(&entries, Some(&agents), None, ALL, no_branch);
        let herds: Vec<_> = all
            .herds
            .iter()
            .map(|h| (h.name.as_str(), h.members.len()))
            .collect();
        assert_eq!(herds, [("live", 1), ("retired", 0)]);
    }

    #[test]
    fn shows_a_herd_whose_members_are_all_gone_without_all() {
        let entries = ledger(vec![entry("b", Some("gone")), entry("d", Some("gone"))]);
        let view = view(&entries, Some(&[]), None, Options::default(), no_branch);
        assert_eq!(view.herds.len(), 1);
        assert_eq!(view.herds[0].name, "gone");
        assert_eq!(names(&view.herds[0].members), ["b", "d"]);
        assert!(view.herds[0].members.iter().all(|m| m.gone));
    }

    #[test]
    fn with_herdr_unreachable_every_member_is_unknown_and_none_is_gone() {
        let entries = ledger(vec![entry("a", Some("prs")), entry("b", None)]);
        let view = view(&entries, None, None, Options::default(), no_branch);
        assert!(!view.herdr_reachable);
        let members = view.herds[0].members.iter().chain(&view.ungrouped);
        for m in members {
            assert_eq!(
                (m.status, m.gone, m.tab.as_deref()),
                (AgentStatus::Unknown, false, None)
            );
        }
    }

    #[test]
    fn counts_live_agents_no_entry_matches_as_strays_and_lists_them_only_when_asked() {
        let entries = ledger(vec![entry("a", None), retired("r", None)]);
        let mut stray = live(None, "w2:p3", Some("sess-x"), AgentStatus::Working);
        stray.cwd = Some("/src/other".into());
        stray.title = Some("fixing CI".into());
        let agents = [
            named("a", AgentStatus::Idle),
            named("r", AgentStatus::Idle),
            live(Some("a"), "w1:p9", Some("sess-impostor"), AgentStatus::Idle),
            stray,
        ];
        // `a`'s name is taken by `a` itself, so the impostor matches nothing.

        let counted = view(&entries, Some(&agents), None, Options::default(), no_branch);
        assert_eq!(counted.strays.count, Some(2));
        assert_eq!(counted.strays.agents, None);

        let listed = view(
            &entries,
            Some(&agents),
            None,
            Options {
                all: false,
                strays: true,
            },
            no_branch,
        );
        let panes: Vec<_> = listed
            .strays
            .agents
            .as_ref()
            .unwrap()
            .iter()
            .map(|s| s.pane.as_str())
            .collect();
        assert_eq!(panes, ["w1:p9", "w2:p3"]);
        assert_eq!(
            listed.strays.agents.unwrap()[1],
            Stray {
                pane: "w2:p3".into(),
                tab: "w2:t3".into(),
                status: AgentStatus::Working,
                cwd: Some("/src/other".into()),
                title: Some("fixing CI".into()),
            }
        );
    }

    #[test]
    fn a_member_hosted_elsewhere_holds_no_slot_here_and_reads_no_pane_here() {
        let laptops = AgentRecord {
            host: Some("laptop".into()),
            ..entry("away", Some("prs"))
        };
        let desktops = AgentRecord {
            host: Some("desktop".into()),
            ..entry("home", Some("prs"))
        };
        let entries = ledger(vec![laptops, desktops]);
        let agents = [
            named("away", AgentStatus::Working),
            named("home", AgentStatus::Idle),
        ];
        let view = view(
            &entries,
            Some(&agents),
            Some("desktop"),
            Options::default(),
            no_branch,
        );
        let herd = &view.herds[0];
        assert_eq!(herd.slots, 1);
        let away = herd.members.iter().find(|m| m.name == "away").unwrap();
        assert_eq!(
            (away.status, away.gone, away.host.as_deref()),
            (AgentStatus::Unknown, false, Some("laptop"))
        );
        let home = herd.members.iter().find(|m| m.name == "home").unwrap();
        assert_eq!(
            (home.status, home.host.as_deref()),
            (AgentStatus::Idle, None)
        );
        assert_eq!(view.strays.count, Some(1));
    }

    #[test]
    fn with_herdr_unreachable_the_stray_count_is_unknown() {
        let view = view(&BTreeMap::new(), None, None, Options::default(), no_branch);
        assert_eq!(view.strays.count, None);
    }

    const NOW_RFC: &str = "2026-11-25T12:00:00Z";

    fn herd_members(members: &[(&str, AgentStatus)]) -> Vec<Member> {
        let entries = ledger(
            members
                .iter()
                .map(|(name, _)| entry(name, Some("prs")))
                .collect(),
        );
        let agents: Vec<Agent> = members
            .iter()
            .map(|(name, status)| named(name, *status))
            .collect();
        let mut herds = view(&entries, Some(&agents), None, Options::default(), no_branch).herds;
        herds.remove(0).members
    }

    fn member_mut<'a>(members: &'a mut [Member], name: &str) -> &'a mut Member {
        members.iter_mut().find(|m| m.name == name).unwrap()
    }

    fn reviewed_ago(members: &mut [Member], name: &str, minutes: u64) {
        let member = member_mut(members, name);
        member.in_review = true;
        member.done_at = Some(now() - Duration::from_secs(minutes * 60));
    }

    fn now() -> SystemTime {
        humantime::parse_rfc3339(NOW_RFC).unwrap()
    }

    #[test]
    fn a_member_in_review_waits_from_its_done_report() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Working)]);
        reviewed_ago(&mut members, "a", 5);
        assert_eq!(
            lead_wait(&members, None, now()),
            LeadWait {
                waiting: 1,
                oldest: Duration::from_secs(300),
                saturated: false,
            }
        );
    }

    #[test]
    fn a_member_herdr_shows_done_without_a_done_report_does_not_wait() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Done)]);
        reviewed_ago(&mut members, "a", 5);
        let wait = lead_wait(&members, None, now());
        assert_eq!((wait.waiting, wait.saturated), (1, false));
    }

    #[test]
    fn an_idle_member_in_review_waits_and_the_oldest_wait_wins() {
        let mut members = herd_members(&[("a", AgentStatus::Idle), ("b", AgentStatus::Idle)]);
        reviewed_ago(&mut members, "a", 5);
        reviewed_ago(&mut members, "b", 9);
        let wait = lead_wait(&members, None, now());
        assert_eq!((wait.waiting, wait.oldest), (2, Duration::from_secs(540)));
    }

    #[test]
    fn an_idle_member_without_a_review_and_a_working_member_do_not_wait() {
        let members = herd_members(&[("a", AgentStatus::Idle), ("b", AgentStatus::Working)]);
        assert_eq!(lead_wait(&members, Some(1), now()).waiting, 0);
    }

    #[test]
    fn an_attended_member_never_waits() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Done)]);
        reviewed_ago(&mut members, "a", 1);
        reviewed_ago(&mut members, "b", 1);
        member_mut(&mut members, "b").attended = true;
        assert_eq!(lead_wait(&members, None, now()).waiting, 1);
    }

    #[test]
    fn a_member_without_a_queue_slot_never_waits() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Done)]);
        reviewed_ago(&mut members, "a", 1);
        reviewed_ago(&mut members, "b", 1);
        member_mut(&mut members, "b").holds_slot = false;
        assert_eq!(lead_wait(&members, Some(2), now()).waiting, 1);
    }

    #[test]
    fn a_gone_member_never_waits() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Done)]);
        reviewed_ago(&mut members, "a", 1);
        reviewed_ago(&mut members, "b", 1);
        member_mut(&mut members, "b").gone = true;
        assert_eq!(lead_wait(&members, None, now()).waiting, 1);
    }

    #[test]
    fn a_gone_slot_holder_neither_waits_nor_keeps_the_rest_from_saturating() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Unknown)]);
        reviewed_ago(&mut members, "a", 1);
        member_mut(&mut members, "b").gone = true;
        let wait = lead_wait(&members, None, now());
        assert_eq!((wait.waiting, wait.saturated), (1, true));
    }

    #[test]
    fn a_blocked_member_holds_a_slot_without_waiting() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Blocked)]);
        reviewed_ago(&mut members, "a", 1);
        let wait = lead_wait(&members, None, now());
        assert_eq!((wait.waiting, wait.saturated), (1, false));
    }

    #[test]
    fn an_unknown_member_holds_a_slot_without_waiting() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Unknown)]);
        reviewed_ago(&mut members, "a", 1);
        let wait = lead_wait(&members, None, now());
        assert_eq!((wait.waiting, wait.saturated), (1, false));
    }

    #[test]
    fn with_max_waiting_saturates_once_that_many_wait() {
        let mut members = herd_members(&[
            ("a", AgentStatus::Done),
            ("b", AgentStatus::Done),
            ("c", AgentStatus::Working),
        ]);
        reviewed_ago(&mut members, "a", 1);
        reviewed_ago(&mut members, "b", 1);
        assert!(lead_wait(&members, Some(2), now()).saturated);
        assert!(!lead_wait(&members, Some(3), now()).saturated);
    }

    #[test]
    fn without_max_waiting_saturates_only_when_every_slot_member_waits() {
        let mut members = herd_members(&[("a", AgentStatus::Done), ("b", AgentStatus::Working)]);
        reviewed_ago(&mut members, "a", 1);
        assert!(!lead_wait(&members, None, now()).saturated);
        member_mut(&mut members, "b").status = AgentStatus::Done;
        reviewed_ago(&mut members, "b", 1);
        assert!(lead_wait(&members, None, now()).saturated);
    }

    #[test]
    fn no_waiting_member_is_never_saturated() {
        let members = herd_members(&[("a", AgentStatus::Idle)]);
        assert!(!lead_wait(&members, Some(1), now()).saturated);
        assert!(!lead_wait(&members, None, now()).saturated);
    }

    #[test]
    fn a_herd_with_no_slot_holder_is_never_saturated() {
        assert!(!lead_wait(&[], None, now()).saturated);
        assert!(!lead_wait(&[], Some(0), now()).saturated);
    }

    #[test]
    fn the_wait_text_counts_whole_minutes_of_the_oldest_wait() {
        let wait = LeadWait {
            waiting: 2,
            oldest: Duration::from_secs(330),
            saturated: true,
        };
        assert_eq!(wait.text(), "waiting on lead: 2, oldest 5m");
    }
}
