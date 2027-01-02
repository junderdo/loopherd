//! `loopherd spawn`: start a named Claude agent in a new tab and record it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use crate::context::SHEPHERD;
use crate::herdr::{
    Agent, AgentStatus, Herdr, NewTab, StartOutcome, WaitOutcome, Workspace, session_limit,
    wait_for_session, wait_for_shell_prompt,
};
use crate::ledger::{AgentRecord, Attended, Ledger, Process, Role};
use crate::prompt::{Unsubmitted, ensure_submitted};
use crate::report::{Mailboxes, member_of_own_pane};
use crate::template::Template;
use crate::trust::Trust;
use crate::worktree::{
    LiveAgent, ensure_detached_clone, ensure_worktree, has_dot_git, is_clone, is_in_member_clone,
    not_a_main_checkout, planned_worktree, refuse_marked_clone, worktree_path,
};

pub const BLOCKED_EXIT: i32 = 3;
/// A spawned member whose prompt isn't confirmed submitted: it is recorded
/// and running, so spawning it again would collide on its name.
pub const UNCONFIRMED_EXIT: i32 = 5;

const SHELL_POLL: Duration = Duration::from_millis(50);
const SESSION_LATER: &str = "the Stop hook records it at the member's first stop";

/// How long a new tab's shell gets to run its rc files, apart from `ready_timeout`.
pub const SHELL_TIMEOUT: Duration = Duration::from_secs(60);

const PROMPT_KEYS: [&str; 5] = ["name", "branch", "worktree", "pane", "shepherd"];

#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub repo: PathBuf,
    pub name: String,
    pub worktree: Option<Checkout>,
    pub workspace: Option<String>,
    pub prompt: Option<Prompt>,
    /// How long Claude gets to become idle.
    pub ready_timeout: Duration,
    pub shell_timeout: Duration,
    pub claude_args: Vec<String>,
    pub member_of: Option<MemberOf>,
    /// The named shepherd whose pane runs the spawn, recorded on a member
    /// in no herd so that shepherd's watch reads it.
    pub shepherd: Option<String>,
}

/// What the agent's worktree has checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checkout {
    /// A worktree on this branch, created if needed.
    Branch(String),
    /// A clone at this slug's path, detached at origin's default branch: a
    /// reused one is moved there, a linked worktree already there kept.
    Detached(String),
    /// A worktree [`Checkout::ensured`] already checked out, used as is.
    Ensured {
        path: PathBuf,
        branch: Option<String>,
    },
}

impl Checkout {
    fn branch(&self) -> Option<&str> {
        match self {
            Checkout::Branch(branch) => Some(branch),
            Checkout::Detached(_) => None,
            Checkout::Ensured { branch, .. } => branch.as_deref(),
        }
    }

    /// Checks the worktree out now, so a spawn of it reads no remote and
    /// moves nothing between a caller's checks of the worktree and its launch.
    pub fn ensured(&self, repo: &Path, herdr: &dyn Herdr) -> Result<Checkout> {
        Ok(Checkout::Ensured {
            path: self.ensure(repo, herdr)?,
            branch: self.branch().map(str::to_string),
        })
    }

    fn ensure(&self, repo: &Path, herdr: &dyn Herdr) -> Result<PathBuf> {
        match self {
            Checkout::Branch(branch) => {
                let dir = worktree_path(repo, branch);
                ensure_worktree(repo, branch, Some(&|| live_agent_in(herdr, &dir)))
            }
            Checkout::Detached(slug) => ensure_detached_clone(repo, slug),
            Checkout::Ensured { path, .. } => Ok(path.clone()),
        }
    }

    fn planned(&self, repo: &Path) -> Result<PathBuf> {
        match self {
            Checkout::Branch(branch) => planned_worktree(repo, branch),
            Checkout::Detached(slug) => Ok(worktree_path(repo, slug)),
            Checkout::Ensured { path, .. } => Ok(path.clone()),
        }
    }
}

/// A live agent whose pane's directory is `dir` or inside it, else one herdr
/// can't say the directory of, as `<name> in pane <id>`.
fn live_agent_in(herdr: &dyn Herdr, dir: &Path) -> Result<Option<LiveAgent>> {
    let agents = herdr.agents()?;
    let Ok(dir) = dir.canonicalize() else {
        return Ok(None);
    };
    let describe = |a: &Agent| {
        let name = (a.name.as_deref()).map_or("an agent".into(), crate::private_names::member);
        format!("{name} in pane {}", a.pane_id)
    };
    let inside = |a: &&Agent| a.cwd.as_deref().is_some_and(|cwd| is_inside(cwd, &dir));
    let unplaced = |a: &&Agent| a.cwd.is_none();
    Ok(match agents.iter().find(inside) {
        Some(a) => Some(LiveAgent::Inside(describe(a))),
        None => agents
            .iter()
            .find(unplaced)
            .map(|a| LiveAgent::Unplaced(describe(a))),
    })
}

/// Whether `cwd` is in `dir`, a canonical path. A deleted `cwd`, which herdr
/// may report as `<path> (deleted)`, is where its nearest existing ancestor is.
fn is_inside(cwd: &Path, dir: &Path) -> bool {
    cwd.ancestors()
        .find_map(|existing| existing.canonicalize().ok())
        .is_some_and(|existing| existing.starts_with(dir))
}

#[cfg(test)]
impl From<&str> for Checkout {
    fn from(branch: &str) -> Self {
        Checkout::Branch(branch.into())
    }
}

/// Set by `loopherd add` and `lead`: the herd and template a member came from.
#[derive(Debug, Clone)]
pub struct MemberOf {
    pub herd: String,
    /// `None` for a lead.
    pub template: Option<String>,
    /// Each param's name and value, also prompt placeholders.
    pub params: Vec<(String, String)>,
    /// Prompt placeholders the ledger doesn't record.
    pub values: Vec<(String, String)>,
    pub role: Option<Role>,
    pub attended: Option<Attended>,
    /// Holds no `max` slot.
    pub no_slot: bool,
    /// Its released lives fold into one `stats` run.
    pub fold: bool,
    pub started_by: Option<crate::ledger::StartedBy>,
}

/// Prompt text and the flag it came from, which errors name.
#[derive(Debug, Clone)]
pub struct Prompt {
    pub source: String,
    pub text: String,
}

#[cfg(test)]
impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Prompt {
            source: "--prompt".into(),
            text: text.into(),
        }
    }
}

/// Where the agent went, and whether it got past startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawned {
    pub tab_id: String,
    pub pane_id: String,
    pub worktree: Option<PathBuf>,
    pub session_id: Option<String>,
    /// Why herdr gave no session for a ready agent.
    pub no_session: Option<String>,
    /// Still at a dialog when the ready timeout ran out.
    pub blocked: bool,
    /// What went wrong recording its start: no `start` entry, or awaiting
    /// marks left behind.
    pub unmarked: Option<String>,
    /// Why its pasted prompt isn't known to be submitted, if it isn't.
    pub unconfirmed: Option<Unconfirmed>,
}

/// Why a spawned member's pasted prompt isn't known to be submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unconfirmed {
    /// The check ran and the prompt still sits in the input box.
    Unsubmitted(String),
    /// herdr failed during the check.
    Herdr(String),
}

impl Unconfirmed {
    fn from_check(err: anyhow::Error) -> Self {
        match err.downcast_ref::<Unsubmitted>() {
            Some(unsubmitted) => Self::Unsubmitted(unsubmitted.to_string()),
            None => Self::Herdr(format!("{err:#}")),
        }
    }

    /// Its `key: why` line.
    fn line(&self) -> String {
        match self {
            Self::Unsubmitted(why) => format!("unsubmitted: {why}"),
            Self::Herdr(why) => format!("herdr error: {why}"),
        }
    }

    pub fn why(&self) -> String {
        match self {
            Self::Unsubmitted(why) => why.clone(),
            Self::Herdr(why) => format!("herdr error: {why}"),
        }
    }
}

impl Spawned {
    /// What went wrong around a spawn that still went ahead.
    pub fn warnings(&self) -> Vec<String> {
        let unmarked = self.unmarked.iter().cloned();
        let no_session = self
            .no_session
            .iter()
            .map(|why| format!("{why}; {SESSION_LATER}"));
        no_session.chain(unmarked).collect()
    }

    /// One `key value` line per fact, then the blocked message if any.
    pub fn report(&self, name: &str) -> (String, i32) {
        let mut lines = vec![
            format!("tab {}", self.tab_id),
            format!("pane {}", self.pane_id),
        ];
        if let Some(path) = &self.worktree {
            lines.push(format!("worktree {}", path.display()));
        }
        lines.push(format!(
            "session {}",
            self.session_id.as_deref().unwrap_or("unknown")
        ));
        lines.extend(self.warnings().iter().map(|w| format!("warning: {w}")));
        if let Some(unconfirmed) = &self.unconfirmed {
            lines.push(unconfirmed.line());
            return (lines.join("\n"), UNCONFIRMED_EXIT);
        }
        if !self.blocked {
            return (lines.join("\n"), 0);
        }
        lines.push(format!(
            "blocked: answer it in pane {}, then run loopherd prompt {name}",
            self.pane_id
        ));
        (lines.join("\n"), BLOCKED_EXIT)
    }
}

enum Readiness {
    /// With why herdr gave no session, if it didn't.
    Ready(Box<Agent>, Option<String>),
    Blocked,
}

/// Runs the spawn. `inherited_workspace` is the caller's, from [`inherited_workspace`].
/// A clone loopherd made is trusted in `trust` before Claude starts in it;
/// with no `trust`, a spawn into a clone fails.
///
/// Errors are prefixed with the step that failed.
pub fn spawn(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    mailboxes: &dyn Mailboxes,
    req: &SpawnRequest,
    inherited_workspace: Option<&str>,
    trust: Option<&Trust>,
) -> Result<Spawned> {
    ensure_name_here(ledger, &req.name).context("name")?;
    let herd = req.member_of.as_ref().map(|member| member.herd.as_str());
    (ledger.refuse_mixed_runs(&req.name, herd)).context("name")?;
    refuse_member_clone(ledger, req).context("worktree")?;
    let (template, workspace, socket) = check(herdr, req, inherited_workspace)?;
    let worktree = match &req.worktree {
        Some(checkout) => Some(checkout.ensure(&req.repo, herdr).context("worktree")?),
        None => None,
    };
    let clone = match &worktree {
        Some(path) if is_clone(&req.repo, path).context("worktree")? => Some(path),
        _ => None,
    };
    let cwd = worktree.as_ref().unwrap_or(&req.repo);
    let env = match (clone, trust) {
        (Some(_), Some(trust)) => trust.pane_env().context("trust")?,
        _ => vec![],
    };
    let tab = herdr
        .create_tab(&workspace.id, cwd, &req.name, &env)
        .context("tab")?;

    let prompt = match template {
        Some(t) => match render_prompt(&t, req, &cwd.display().to_string(), &tab) {
            Ok(text) => Some(text),
            Err(e) => return Err(close_after_failure(herdr, &tab, e.context("prompt"))),
        },
        None => None,
    };

    if let Err(e) = wait_for_shell_prompt(herdr, &tab.pane_id, req.shell_timeout, SHELL_POLL) {
        return Err(close_after_failure(herdr, &tab, e.context("start")));
    }
    // Last before Claude starts, leaving another Claude's save the least time to drop it.
    if let Some(path) = clone {
        let granted = match trust {
            Some(trust) => trust.grant(path),
            None => Err(anyhow!(
                "no Claude Code config to trust {} in",
                path.display()
            )),
        };
        if let Err(e) = granted {
            return Err(close_after_failure(herdr, &tab, e.context("trust")));
        }
    }
    let readiness = match start_until_ready(herdr, req, &tab) {
        Ok(r) => r,
        Err(e) => return Err(close_after_failure(herdr, &tab, e.context("start"))),
    };

    let mut record = AgentRecord {
        name: req.name.clone(),
        pane_id: tab.pane_id.clone(),
        env_pane_id: None,
        env_pane_shell: None,
        tab_id: Some(tab.tab_id.clone()),
        session_id: None,
        repo: req.repo.clone(),
        worktree: worktree.clone(),
        branch: Some(req.branch().unwrap_or_default().to_string()),
        workspace: workspace.id,
        workspace_label: Some(workspace.label),
        claude_args: req.claude_args.clone(),
        prompt: prompt.clone(),
        prompt_sent: false,
        created: humantime::format_rfc3339_seconds(SystemTime::now()).to_string(),
        retired: false,
        retired_at: None,
        outcome: None,
        released_at: None,
        herd: req.member_of.as_ref().map(|m| m.herd.clone()),
        shepherd: req.shepherd.clone().filter(|_| req.member_of.is_none()),
        template: req.member_of.as_ref().and_then(|m| m.template.clone()),
        params: req
            .member_of
            .as_ref()
            .map(|m| m.params.iter().cloned().collect()),
        socket: Some(socket),
        process: None,
        role: req.member_of.as_ref().and_then(|m| m.role.clone()),
        attended: req.member_of.as_ref().and_then(|m| m.attended.clone()),
        restarted_at: None,
        started_by: req.member_of.as_ref().and_then(|m| m.started_by.clone()),
        host: None,
        no_slot: req.member_of.as_ref().is_some_and(|m| m.no_slot),
        fold: req.member_of.as_ref().is_some_and(|m| m.fold),
        after_merge: None,
        merged_prs: Default::default(),
        unsandboxed: None,
        sockets_unblocked: None,
        claude_config_dir: clone.and(trust).and_then(Trust::session_dir),
        earlier: vec![],
        unknown: Default::default(),
    };
    let (agent, no_session) = match readiness {
        Readiness::Blocked => {
            let unmarked = record_started(ledger, mailboxes, record)?;
            return Ok(Spawned {
                tab_id: tab.tab_id,
                pane_id: tab.pane_id,
                worktree,
                session_id: None,
                no_session: None,
                blocked: true,
                unmarked,
                unconfirmed: None,
            });
        }
        Readiness::Ready(agent, no_session) => (*agent, no_session),
    };
    record.session_id = agent.session_id.clone();
    let sent = match &prompt {
        Some(text) => herdr.prompt(&req.name, text).context("prompt"),
        None => Ok(()),
    };
    record.prompt_sent = sent.is_ok() && prompt.is_some();
    let unmarked = record_started(ledger, mailboxes, record)?;
    sent?;
    // The member is recorded and running, so a failed check is reported, not
    // returned, letting callers finish their bookkeeping for it.
    let unconfirmed = prompt.as_ref().and_then(|text| {
        let not_idle_before = agent.status != AgentStatus::Idle;
        ensure_submitted(herdr, &req.name, &tab.pane_id, text, not_idle_before)
            .with_context(|| format!("checking {}'s prompt was submitted", req.name))
            .err()
            .map(Unconfirmed::from_check)
    });
    Ok(Spawned {
        tab_id: tab.tab_id,
        pane_id: tab.pane_id,
        worktree,
        session_id: agent.session_id,
        no_session,
        blocked: false,
        unmarked,
        unconfirmed,
    })
}

/// Records the member, then marks its start; a failed mark is only a
/// warning, since the member is already running.
fn record_started(
    ledger: &mut dyn Ledger,
    mailboxes: &dyn Mailboxes,
    record: AgentRecord,
) -> Result<Option<String>> {
    let name = record.name.clone();
    ledger.record(record).context("ledger")?;
    Ok(ledger
        .started(mailboxes, &name, SystemTime::now(), false)
        .unwrap_or_else(|e| Some(format!("no start entry in its mailbox: {e:#}"))))
}

impl SpawnRequest {
    /// The worktree's branch; `None` without a worktree or when detached.
    pub fn branch(&self) -> Option<&str> {
        self.worktree.as_ref().and_then(Checkout::branch)
    }

    /// The worktree spawn would use, with read-only git calls.
    pub fn planned_worktree(&self) -> Result<Option<PathBuf>> {
        self.worktree
            .as_ref()
            .map(|checkout| checkout.planned(&self.repo).context("worktree"))
            .transpose()
    }
}

/// Fails when `req` would make a worktree from a clone the ledger records a
/// member in, retired or not, even one whose member removed its clone marker.
pub fn refuse_member_clone(ledger: &dyn Ledger, req: &SpawnRequest) -> Result<()> {
    match req.worktree {
        Some(_) => refuse_recorded_clone(ledger, &req.repo),
        None => Ok(()),
    }
}

/// Fails when a herd's `repo` is a member's clone, by the ledger or by its
/// clone marker, before anything runs in it. A `repo` that is no git checkout
/// has no marker to read.
pub fn refuse_clone_as_herd_repo(ledger: &dyn Ledger, repo: &Path) -> Result<()> {
    refuse_clone_among(&ledger.entries().context("ledger")?, ledger.host(), repo)
}

/// [`refuse_clone_as_herd_repo`] by a ledger's `entries` already read on the
/// host `here`.
pub fn refuse_clone_among(
    entries: &BTreeMap<String, AgentRecord>,
    here: Option<&str>,
    repo: &Path,
) -> Result<()> {
    refuse_recorded_among(entries, here, repo)?;
    match has_dot_git(repo) {
        true => refuse_marked_clone(repo),
        false => Ok(()),
    }
}

fn refuse_recorded_clone(ledger: &dyn Ledger, repo: &Path) -> Result<()> {
    refuse_recorded_among(&ledger.entries().context("ledger")?, ledger.host(), repo)
}

fn refuse_recorded_among(
    entries: &BTreeMap<String, AgentRecord>,
    here: Option<&str>,
    repo: &Path,
) -> Result<()> {
    let runs = entries
        .values()
        .flat_map(|record| std::iter::once(record).chain(&record.earlier))
        .filter(|run| run.hosted_elsewhere(here).is_none());
    for run in runs {
        if let Some(worktree) = &run.worktree
            && is_in_member_clone(repo, worktree, &run.repo)?
        {
            bail!(not_a_main_checkout(repo));
        }
    }
    Ok(())
}

/// What spawn would do, found with read-only herdr and git calls.
#[derive(Debug)]
pub struct Preview {
    pub workspace_label: String,
    pub worktree: Option<PathBuf>,
    /// Rendered, with `{pane}` left in since no pane exists yet.
    pub prompt: Option<String>,
}

/// Runs spawn's checks and renders its prompt, creating nothing.
pub fn preview(
    herdr: &dyn Herdr,
    req: &SpawnRequest,
    inherited_workspace: Option<&str>,
) -> Result<Preview> {
    let (template, workspace, _) = check(herdr, req, inherited_workspace)?;
    let worktree = req.planned_worktree()?;
    let cwd = worktree.as_ref().unwrap_or(&req.repo);
    let unborn = NewTab {
        tab_id: String::new(),
        pane_id: "{pane}".into(),
    };
    let prompt = template
        .map(|t| render_prompt(&t, req, &crate::private_names::path(cwd), &unborn))
        .transpose()
        .context("prompt")?;
    Ok(Preview {
        workspace_label: workspace.label,
        worktree,
        prompt,
    })
}

/// Everything spawn checks before it creates anything.
fn check(
    herdr: &dyn Herdr,
    req: &SpawnRequest,
    inherited_workspace: Option<&str>,
) -> Result<(Option<Template>, Workspace, PathBuf)> {
    validate_name(&req.name).context("name")?;
    let template = parse_prompt(req).context("prompt")?;
    ensure_name_free(herdr, &req.name).context("name")?;
    let workspace = resolve_workspace(herdr, req.workspace.as_deref(), inherited_workspace)
        .context("workspace")?;
    let socket = herdr.socket().context(
        "herdr didn't say which socket it serves; set HERDR_SOCKET_PATH, or the member's stops can't be matched to it",
    )?;
    Ok((template, workspace, socket))
}

fn parse_prompt(req: &SpawnRequest) -> Result<Option<Template>> {
    let Some(Prompt { source, text }) = &req.prompt else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        bail!("{source} is empty");
    }
    let template = Template::parse(text)?;
    template.check(member_values(req).keys().copied().chain(PROMPT_KEYS))?;
    Ok(Some(template))
}

/// `{herd}` and the params, for a herd member; nothing otherwise.
fn member_values(req: &SpawnRequest) -> HashMap<&str, &str> {
    let Some(member) = &req.member_of else {
        return HashMap::new();
    };
    let params = member.params.iter().chain(&member.values);
    params
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .chain([("herd", member.herd.as_str())])
        .collect()
}

fn render_prompt(
    template: &Template,
    req: &SpawnRequest,
    worktree: &str,
    tab: &NewTab,
) -> Result<String> {
    let mut values = member_values(req);
    values.extend([
        ("name", req.name.as_str()),
        ("branch", req.branch().unwrap_or("")),
        ("worktree", worktree),
        ("pane", tab.pane_id.as_str()),
    ]);
    // A herd member's shepherd comes with its herd's values; a member in no herd is its adder's.
    let adder = req.shepherd.as_deref().unwrap_or(crate::context::SHEPHERD);
    values.entry("shepherd").or_insert(adder);
    let text = template.render(&values)?;
    if let Some(Prompt { source, .. }) = &req.prompt
        && text.trim().is_empty()
    {
        bail!("{source} is empty once rendered");
    }
    Ok(text)
}

/// Whether `name` matches `[a-z][a-z0-9_-]{0,31}`, as every member's must.
pub fn is_member_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub fn validate_name(name: &str) -> Result<()> {
    if !is_member_name(name) {
        bail!("{name:?} must match [a-z][a-z0-9_-]{{0,31}}");
    }
    if name == SHEPHERD {
        bail!("{name} is reserved: the shepherd's handoff is handoffs/{SHEPHERD}/");
    }
    if crate::context::is_shepherd(name) {
        bail!("{name} is reserved: shepherd-<name> is a shepherd's name");
    }
    Ok(())
}

/// Refuses `name` while another host's member holds it, before anything is
/// started. The herd's host may reuse a retired one, as its stores continue
/// that name's history; a joined machine's would start over, so it may not.
pub fn ensure_name_here(ledger: &dyn Ledger, name: &str) -> Result<()> {
    let entries = ledger.entries().context("ledger")?;
    let live_elsewhere = || {
        entries
            .get(name)
            .filter(|r| !r.retired)
            .and_then(|r| r.hosted_elsewhere(ledger.host()))
    };
    match ledger.held_elsewhere(name).or_else(live_elsewhere) {
        Some(host) => bail!("{name} runs on {host}; pick another name, or start it there"),
        None => Ok(()),
    }
}

pub fn ensure_name_free(herdr: &dyn Herdr, name: &str) -> Result<()> {
    if let Some(agent) = herdr
        .agents()?
        .into_iter()
        .find(|a| a.name.as_deref() == Some(name))
    {
        bail!("{name} is already a live agent in pane {}", agent.pane_id);
    }
    Ok(())
}

/// The workspace a spawn from the pane `own_pane` of the herdr at `socket`,
/// by a process with `own_lineage` as itself and its ancestors, defaults to:
/// `env_workspace`, `$HERDR_WORKSPACE_ID`, unless the caller is a member
/// moved to another workspace, whose agent inherited its old one.
pub fn inherited_workspace(
    entries: &BTreeMap<String, AgentRecord>,
    own_pane: Option<&str>,
    own_lineage: &[Process],
    socket: Option<&Path>,
    here: Option<&str>,
    env_workspace: Option<String>,
) -> Option<String> {
    let moved = |m: &&AgentRecord| own_pane != Some(m.pane_id.as_str());
    own_pane
        .and_then(|pane| member_of_own_pane(entries, pane, own_lineage, socket, here))
        .filter(moved)
        .map(|member| member.workspace.clone())
        .or(env_workspace)
}

fn resolve_workspace(
    herdr: &dyn Herdr,
    label: Option<&str>,
    inherited: Option<&str>,
) -> Result<Workspace> {
    let workspaces = herdr.workspaces()?;
    let Some(label) = label else {
        let id = inherited
            .ok_or_else(|| anyhow!("not running inside herdr; pass --workspace <label>"))?;
        return workspaces
            .into_iter()
            .find(|w| w.id == id)
            .ok_or_else(|| anyhow!("no workspace {id}"));
    };
    let mut matches = workspaces.into_iter().filter(|w| w.label == label);
    match (matches.next(), matches.next()) {
        (Some(w), None) => Ok(w),
        (None, _) => bail!("no workspace labeled {label:?}"),
        (Some(_), Some(_)) => bail!("more than one workspace is labeled {label:?}"),
    }
}

fn start_until_ready(herdr: &dyn Herdr, req: &SpawnRequest, tab: &NewTab) -> Result<Readiness> {
    let deadline = Instant::now() + req.ready_timeout;
    match herdr.start_claude(&req.name, &tab.pane_id, req.ready_timeout, &req.claude_args)? {
        StartOutcome::Ready(agent) => return Ok(with_session(herdr, &req.name, agent, deadline)),
        StartOutcome::Blocked => {}
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match herdr.wait(&req.name, &[AgentStatus::Idle], remaining)? {
        WaitOutcome::Reached => Ok(with_session(
            herdr,
            &req.name,
            herdr.agent(&req.name)?,
            deadline,
        )),
        WaitOutcome::TimedOut => match herdr.agent(&req.name)?.status {
            AgentStatus::Blocked => Ok(Readiness::Blocked),
            status => bail!(
                "agent not idle after {}s (status {status:?})",
                req.ready_timeout.as_secs()
            ),
        },
    }
}

fn with_session(herdr: &dyn Herdr, name: &str, agent: Agent, deadline: Instant) -> Readiness {
    let limit = session_limit(deadline);
    let (agent, no_session) = wait_for_session(herdr, name, agent, Instant::now(), limit);
    Readiness::Ready(Box::new(agent), no_session.map(|why| why.to_string()))
}

fn close_after_failure(herdr: &dyn Herdr, tab: &NewTab, err: anyhow::Error) -> anyhow::Error {
    match herdr.close_tab(&tab.tab_id) {
        Ok(()) => err,
        Err(close) => err.context(format!(
            "also failed to close tab {}: {close:#}",
            tab.tab_id
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr, Startup};
    use crate::ledger::MemLedger;
    use crate::process::PANE_SHELL;
    use crate::report::FileMailboxes;
    #[cfg(unix)]
    use crate::worktree::testing::current_branch;
    use crate::worktree::testing::repo_with_origin;
    use crate::worktree::testing::{behind_origin, git_in, git_processes, head, linked_worktree};

    /// Trust kept beside `repo`'s project dir, which a test's temp dir holds.
    fn trust_beside(repo: &Path) -> Trust {
        Trust::under(repo.parent().unwrap_or(Path::new("/nonexistent")))
    }

    fn request(name: &str) -> SpawnRequest {
        SpawnRequest {
            repo: PathBuf::from("/src/repo"),
            name: name.into(),
            worktree: None,
            workspace: None,
            prompt: Some("start work".into()),
            ready_timeout: Duration::from_secs(60),
            shell_timeout: SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        }
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "loopherd"), ("w2", "my-app")])
    }

    fn run(herdr: &FakeHerdr, ledger: &mut MemLedger, req: &SpawnRequest) -> Result<Spawned> {
        spawn(
            herdr,
            ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
    }

    fn trusted(repo: &Path) -> serde_json::Value {
        let file = repo.parent().unwrap().join("claude.json");
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn a_members_clone_is_trusted_before_claude_starts_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = herdr();
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/new".into()),
            ..request("a")
        };

        run(&herdr, &mut MemLedger::default(), &req).unwrap();

        let wt = root.path().join("proj/worktrees/feat-new");
        let key = wt.to_str().unwrap();
        assert_eq!(
            trusted(&repo)["projects"][key]["hasTrustDialogAccepted"],
            true
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_members_claude_reads_the_config_dir_its_clone_was_trusted_in() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let config_dir = root.path().join("claude-config");
        let paths = crate::herd::Paths {
            claude_json: config_dir.join(".claude.json"),
            claude_config_dir: Some(config_dir.clone()),
            ..crate::herd::Paths::under(root.path())
        };
        let trust = Trust::of(&paths);
        let herdr = herdr();
        let req = SpawnRequest {
            repo,
            worktree: Some("feat/new".into()),
            ..request("a")
        };
        let mut ledger = MemLedger::default();

        let spawned = spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust),
        )
        .unwrap();

        let dir = config_dir.to_str().unwrap().to_string();
        assert_eq!(
            herdr.tab_env(&spawned.pane_id),
            [("CLAUDE_CONFIG_DIR".to_string(), dir)]
        );
        let config: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(config_dir.join(".claude.json")).unwrap(),
        )
        .unwrap();
        let wt = root.path().join("proj/worktrees/feat-new");
        assert_eq!(
            config["projects"][wt.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(ledger.0["a"].claude_config_dir, Some(config_dir));
    }

    #[test]
    #[cfg(unix)]
    fn a_clone_member_started_without_a_config_dir_records_the_homes() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let trust = Trust::of(&crate::herd::Paths::under(root.path()));
        let mut ledger = MemLedger::default();
        let mailboxes = FileMailboxes::at(std::path::Path::new("/nonexistent/reports"));
        let clone = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/new".into()),
            ..request("a")
        };
        crate::worktree::testing::linked_worktree(&repo, "feat/old");
        let linked = SpawnRequest {
            repo,
            worktree: Some("feat/old".into()),
            ..request("b")
        };

        for req in [&clone, &linked] {
            spawn(
                &herdr(),
                &mut ledger,
                &mailboxes,
                req,
                Some("w1"),
                Some(&trust),
            )
            .unwrap();
        }

        assert_eq!(
            ledger.0["a"].claude_config_dir,
            Some(PathBuf::from("/home/me/.claude"))
        );
        assert_eq!(ledger.0["b"].claude_config_dir, None);
    }

    #[test]
    #[cfg(unix)]
    fn a_member_trusted_in_the_homes_config_gets_no_config_dir() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = herdr();
        let req = SpawnRequest {
            repo,
            worktree: Some("feat/new".into()),
            ..request("a")
        };

        let spawned = run(&herdr, &mut MemLedger::default(), &req).unwrap();

        assert!(herdr.tab_env(&spawned.pane_id).is_empty());
    }

    #[test]
    fn a_linked_worktree_is_not_trusted() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        crate::worktree::testing::linked_worktree(&repo, "feat/old");
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/old".into()),
            ..request("a")
        };

        run(&herdr(), &mut MemLedger::default(), &req).unwrap();

        assert!(!root.path().join("proj/claude.json").exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_member_whose_trust_cant_be_written_is_not_started() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        std::fs::write(root.path().join("proj/claude.json"), "not json").unwrap();
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo,
            worktree: Some("feat/new".into()),
            ..request("a")
        };

        let err = run(&herdr, &mut ledger, &req).unwrap_err();

        assert!(format!("{err:#}").starts_with("trust: "), "{err:#}");
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn the_shepherds_name_is_reserved_for_its_handoff() {
        let herdr = herdr();
        let err = run(&herdr, &mut MemLedger::default(), &request("shepherd")).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "name: shepherd is reserved: the shepherd's handoff is handoffs/shepherd/"
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_named_shepherds_name_is_reserved_as_the_shepherds_is() {
        let herdr = herdr();
        let err = run(&herdr, &mut MemLedger::default(), &request("shepherd-2")).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "name: shepherd-2 is reserved: shepherd-<name> is a shepherd's name"
        );
        assert!(herdr.tabs().is_empty());
        assert!(run(&herdr, &mut MemLedger::default(), &request("shepherds")).is_ok());
    }

    #[test]
    fn rejects_names_outside_herdrs_pattern_before_creating_anything() {
        let long = format!("a{}", "b".repeat(32));
        for bad in [
            "",
            "Agent",
            "1st",
            "-x",
            "has space",
            "dot.name",
            long.as_str(),
        ] {
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            let err = run(&herdr, &mut ledger, &request(bad)).unwrap_err();
            assert!(format!("{err:#}").starts_with("name: "), "{bad:?}: {err:#}");
            assert!(herdr.tabs().is_empty());
        }
        let max = format!("a{}", "b".repeat(31));
        for good in ["a", "lh-9", "x_1-y", max.as_str()] {
            assert!(
                run(&herdr(), &mut MemLedger::default(), &request(good)).is_ok(),
                "{good}"
            );
        }
    }

    #[test]
    fn a_name_held_by_a_live_agent_fails_before_anything_is_created() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = herdr().with_agent("taken");
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo,
            worktree: Some("feat/new".into()),
            ..request("taken")
        };
        let err = run(&herdr, &mut ledger, &req).unwrap_err();
        assert!(
            format!("{err:#}").contains("already a live agent"),
            "{err:#}"
        );
        assert!(herdr.tabs().is_empty());
        assert!(!root.path().join("proj/worktrees").exists());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_name_another_host_holds_is_refused_until_that_member_retires() {
        let mut ledger = MemLedger::default();
        run(&herdr(), &mut ledger, &request("a")).unwrap();
        ledger.0.get_mut("a").unwrap().host = Some("laptop".into());

        let err = run(&herdr(), &mut ledger, &request("a")).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "name: a runs on laptop; pick another name, or start it there"
        );

        ledger.0.get_mut("a").unwrap().retired = true;
        run(&herdr(), &mut ledger, &request("a")).unwrap();
        assert_eq!(ledger.0["a"].host, None);
        assert!(!ledger.0["a"].retired);
    }

    #[test]
    fn a_joined_machine_never_reuses_a_name_another_host_retired() {
        let dir = tempfile::tempdir().unwrap();
        let retired: AgentRecord = serde_json::from_value(serde_json::json!({
            "name": "a", "pane_id": "w1:p1", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "retired": true, "host": "desk",
        }))
        .unwrap();
        let others = BTreeMap::from([("a".to_string(), retired)]);
        let ledger = crate::ledger::FileLedger::beside(
            dir.path().join("ledger.json"),
            "laptop".into(),
            others,
        );

        let err = ensure_name_here(&ledger, "a").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "a runs on desk; pick another name, or start it there"
        );
    }

    #[test]
    fn workspace_defaults_to_the_inherited_one() {
        let herdr = herdr();
        run(&herdr, &mut MemLedger::default(), &request("a")).unwrap();
        assert_eq!(herdr.tabs()[0].workspace_id, "w1");
    }

    #[test]
    fn a_member_moved_to_another_workspace_spawns_into_its_current_one() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let lead = spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &request("lead-a"),
            Some("w1"),
            None,
        )
        .unwrap();
        let inherited_under =
            |lineage: &[Process], ledger: &MemLedger, pane: &str, env: &str, socket: &str| {
                inherited_workspace(
                    &ledger.0,
                    Some(pane),
                    lineage,
                    Some(Path::new(socket)),
                    None,
                    Some(env.into()),
                )
            };
        let inherited = |ledger: &MemLedger, pane: &str, env: &str, socket: &str| {
            inherited_under(&[PANE_SHELL], ledger, pane, env, socket)
        };
        assert_eq!(
            inherited(&ledger, &lead.pane_id, "w1", FAKE_SOCKET).as_deref(),
            Some("w1")
        );

        let moved = ledger.0.get_mut("lead-a").unwrap();
        moved.env_pane_id = Some(lead.pane_id.clone());
        moved.env_pane_shell = Some(PANE_SHELL);
        moved.pane_id = "w2:p9".into();
        moved.workspace = "w2".into();
        let workspace = inherited(&ledger, &lead.pane_id, "w1", FAKE_SOCKET);
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &request("b"),
            workspace.as_deref(),
            None,
        )
        .unwrap();

        assert_eq!(herdr.tabs()[1].workspace_id, "w2");
        let cases = [
            (lead.pane_id.as_str(), "/run/other.sock", "w1"),
            ("w2:p9", FAKE_SOCKET, "w3"),
            ("w1:p77", FAKE_SOCKET, "w1"),
        ];
        for (pane, socket, env) in cases {
            assert_eq!(
                inherited(&ledger, pane, env, socket).as_deref(),
                Some(env),
                "{pane} on {socket}"
            );
        }
        let stranger = [Process {
            pid: 20,
            start: 910,
        }];
        assert_eq!(
            inherited_under(&stranger, &ledger, &lead.pane_id, "w1", FAKE_SOCKET).as_deref(),
            Some("w1")
        );
        ledger.0.get_mut("lead-a").unwrap().host = Some("laptop".into());
        assert_eq!(
            inherited(&ledger, &lead.pane_id, "w1", FAKE_SOCKET).as_deref(),
            Some("w1"),
            "a member hosted elsewhere"
        );
    }

    #[test]
    fn workspace_flag_picks_a_workspace_by_label() {
        let herdr = herdr();
        let req = SpawnRequest {
            workspace: Some("my-app".into()),
            ..request("a")
        };
        run(&herdr, &mut MemLedger::default(), &req).unwrap();
        assert_eq!(herdr.tabs()[0].workspace_id, "w2");
    }

    #[test]
    fn outside_herdr_a_missing_workspace_flag_is_an_error() {
        let herdr = herdr();
        let err = spawn(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &request("a"),
            None,
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").starts_with("workspace: "), "{err:#}");
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn an_unknown_workspace_label_is_an_error() {
        let req = SpawnRequest {
            workspace: Some("nope".into()),
            ..request("a")
        };
        let err = run(&herdr(), &mut MemLedger::default(), &req).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "workspace: no workspace labeled \"nope\""
        );
    }

    #[test]
    fn without_a_worktree_the_agent_runs_in_the_repo() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(herdr.tabs()[0].cwd, PathBuf::from("/src/repo"));
        assert_eq!(ledger.0["a"].worktree, None);
        assert_eq!(ledger.0["a"].branch.as_deref(), Some(""));
    }

    #[test]
    #[cfg(unix)]
    fn with_a_worktree_the_agent_runs_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feature/existing".into()),
            ..request("a")
        };
        let spawned = run(&herdr, &mut ledger, &req).unwrap();
        let wt = root.path().join("proj/worktrees/feature-existing");
        assert_eq!(
            spawned.report("a").0,
            format!(
                "tab w1:t1\npane w1:p1\nworktree {}\nsession session-a",
                wt.display()
            )
        );
        assert_eq!(herdr.tabs()[0].cwd, wt);
        assert_eq!(current_branch(&wt), "feature/existing");
        assert_eq!(ledger.0["a"].worktree, Some(wt));
        assert_eq!(ledger.0["a"].branch.as_deref(), Some("feature/existing"));
        assert_eq!(ledger.0["a"].repo, repo);
    }

    fn spawned_member(root: &Path) -> (MemLedger, PathBuf, PathBuf) {
        let repo = repo_with_origin(root);
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/x".into()),
            ..request("a")
        };
        let clone = run(&herdr(), &mut ledger, &req).unwrap().worktree.unwrap();
        (ledger, repo, clone)
    }

    fn unmark(clone: &Path) {
        git_in(clone, &["config", "--unset", "loopherd.checkout"]);
    }

    fn assert_refused_as_repo(ledger: &mut MemLedger, repo: &Path) {
        for worktree in [
            Checkout::Branch("feat/y".into()),
            Checkout::Detached("lead-y".into()),
        ] {
            let req = SpawnRequest {
                repo: repo.to_path_buf(),
                worktree: Some(worktree),
                ..request("b")
            };
            let herdr = herdr();
            let before = git_processes();

            let err = run(&herdr, ledger, &req).unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "worktree: {} is a member's clone, not a main checkout",
                    repo.display()
                )
            );
            assert_eq!(git_processes(), before);
            assert!(herdr.tabs().is_empty());
        }
    }

    #[test]
    fn a_member_clone_whose_member_unset_its_marker_is_refused_as_repo() {
        let root = tempfile::tempdir().unwrap();
        let (mut ledger, _, clone) = spawned_member(root.path());
        unmark(&clone);

        assert_refused_as_repo(&mut ledger, &clone);

        ledger.0.get_mut("a").unwrap().retired = true;
        assert_refused_as_repo(&mut ledger, &clone);

        let earlier = ledger.0.remove("a").unwrap();
        let mut later = earlier.clone();
        later.worktree = None;
        later.earlier = vec![earlier];
        ledger.0.insert("a".into(), later);
        assert_refused_as_repo(&mut ledger, &clone);
    }

    #[test]
    fn a_linked_worktree_of_an_unmarked_member_clone_is_refused_as_repo() {
        let root = tempfile::tempdir().unwrap();
        let (mut ledger, _, clone) = spawned_member(root.path());
        unmark(&clone);
        let linked = root.path().join("linked");
        git_in(
            &clone,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );

        assert_refused_as_repo(&mut ledger, &linked);
    }

    #[test]
    fn a_member_clone_whose_git_dir_was_moved_out_is_refused_as_repo() {
        let root = tempfile::tempdir().unwrap();
        let (mut ledger, _, clone) = spawned_member(root.path());
        unmark(&clone);
        let moved = root.path().join("moved-git");
        std::fs::rename(clone.join(".git"), &moved).unwrap();
        std::fs::write(clone.join(".git"), format!("gitdir: {}\n", moved.display())).unwrap();

        assert_refused_as_repo(&mut ledger, &clone);
    }

    #[test]
    fn a_recorded_worktree_sharing_the_main_checkouts_git_dir_still_serves_as_repo() {
        let root = tempfile::tempdir().unwrap();
        let (mut ledger, repo, _) = spawned_member(root.path());
        let linked = linked_worktree(&repo, "feat/linked");
        for (name, recorded) in [("b", &linked), ("c", &repo)] {
            ledger.0.get_mut("a").unwrap().worktree = Some(recorded.clone());
            let req = SpawnRequest {
                repo: recorded.clone(),
                worktree: Some(Checkout::Branch(format!("feat/{name}"))),
                ..request(name)
            };

            run(&herdr(), &mut ledger, &req).unwrap();
        }
    }

    #[test]
    fn an_answer_cuts_a_private_member_working_in_a_kept_worktree() {
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "topsecret", "bobby", "");
        let dir = tempfile::tempdir().unwrap();
        let herdr = herdr().with_agent_at("bobby", "w2:p7", dir.path());

        let found = crate::private_names::answering(&answer, || live_agent_in(&herdr, dir.path()));

        match found.unwrap() {
            Some(LiveAgent::Inside(who)) => assert_eq!(who, "[private] in pane w2:p7"),
            _ => panic!("no agent in it"),
        }
    }

    #[test]
    fn a_kept_worktree_a_live_agent_works_in_is_not_moved_to_origins_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let kept = ensure_worktree(&repo, "feat/x", None).unwrap();
        let (kept, _) = behind_origin(root.path(), kept);
        let before = head(&kept);
        let inside = kept.join("src");
        std::fs::create_dir(&inside).unwrap();
        let herdr = herdr().with_agent_at("b-x", "w2:p7", &inside);
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/x".into()),
            ..request("a")
        };

        run(&herdr, &mut MemLedger::default(), &req).unwrap();

        assert_eq!(herdr.tabs()[0].cwd, kept);
        assert_eq!(head(&kept), before);
    }

    #[test]
    fn a_kept_worktree_is_not_moved_under_an_agent_whose_directory_in_it_was_deleted() {
        for gone in ["target (deleted)", "target/debug (deleted)"] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let kept = ensure_worktree(&repo, "feat/x", None).unwrap();
            let (kept, _) = behind_origin(root.path(), kept);
            let before = head(&kept);
            let herdr = herdr().with_agent_at("b-x", "w2:p7", &kept.join(gone));
            let req = SpawnRequest {
                repo: repo.clone(),
                worktree: Some("feat/x".into()),
                ..request("a")
            };

            run(&herdr, &mut MemLedger::default(), &req).unwrap();

            assert_eq!(head(&kept), before, "{gone}");
        }
    }

    #[test]
    fn an_agent_whose_deleted_directory_was_elsewhere_doesnt_stop_catch_up() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let kept = ensure_worktree(&repo, "feat/x", None).unwrap();
        let (kept, theirs) = behind_origin(root.path(), kept);
        let herdr = herdr().with_agent_at("b-y", "w2:p7", &root.path().join("gone (deleted)"));
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/x".into()),
            ..request("a")
        };

        run(&herdr, &mut MemLedger::default(), &req).unwrap();

        assert_eq!(head(&kept), theirs);
    }

    #[test]
    fn an_agent_in_a_worktree_is_named_before_one_herdr_cant_place() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = herdr()
            .with_live_agent(Some("b-y"), None, "w2:p7")
            .with_agent_at("b-x", "w2:p8", dir.path());

        assert_eq!(
            live_agent_in(&herdr, dir.path()).unwrap(),
            Some(LiveAgent::Inside("b-x in pane w2:p8".into()))
        );
    }

    #[test]
    fn a_kept_worktree_is_not_moved_while_an_agent_works_where_herdr_cant_say() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let kept = ensure_worktree(&repo, "feat/x", None).unwrap();
        let (kept, _) = behind_origin(root.path(), kept);
        let before = head(&kept);
        let herdr = herdr().with_live_agent(Some("b-y"), None, "w2:p7");
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/x".into()),
            ..request("a")
        };

        run(&herdr, &mut MemLedger::default(), &req).unwrap();

        assert_eq!(head(&kept), before);
    }

    #[test]
    fn an_agent_outside_a_kept_worktree_doesnt_stop_its_catch_up() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let kept = ensure_worktree(&repo, "feat/x", None).unwrap();
        let (kept, theirs) = behind_origin(root.path(), kept);
        let herdr = herdr().with_agent_at("b-y", "w2:p7", root.path());
        let req = SpawnRequest {
            repo: repo.clone(),
            worktree: Some("feat/x".into()),
            ..request("a")
        };

        run(&herdr, &mut MemLedger::default(), &req).unwrap();

        assert_eq!(head(&kept), theirs);
    }

    #[test]
    fn starts_claude_in_a_tab_labeled_with_the_name_and_passes_args_through() {
        let herdr = herdr();
        let req = SpawnRequest {
            claude_args: vec!["--model".into(), "opus".into()],
            ..request("worker")
        };
        run(&herdr, &mut MemLedger::default(), &req).unwrap();
        let tabs = herdr.tabs();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].label, "worker");
        let started = herdr.started();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].name, "worker");
        assert_eq!(started[0].pane_id, "w1:p1");
        assert_eq!(started[0].args, vec!["--model", "opus"]);
    }

    #[test]
    fn records_the_workspace_label_and_claude_args_for_revive() {
        for (flag, inherited) in [(Some("my-app"), None), (None, Some("w2"))] {
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            let req = SpawnRequest {
                workspace: flag.map(str::to_string),
                claude_args: vec!["--model".into(), "opus".into()],
                ..request("a")
            };
            spawn(
                &herdr,
                &mut ledger,
                &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
                &req,
                inherited,
                None,
            )
            .unwrap();
            let rec = &ledger.0["a"];
            assert_eq!(rec.workspace, "w2");
            assert_eq!(rec.workspace_label.as_deref(), Some("my-app"));
            assert_eq!(rec.claude_args, vec!["--model", "opus"]);
        }
    }

    #[test]
    fn a_ready_agent_gets_the_prompt_and_is_recorded() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(
            spawned.report("a"),
            ("tab w1:t1\npane w1:p1\nsession session-a".into(), 0)
        );
        assert_eq!(herdr.prompts(), vec![("a".into(), "start work".into())]);
        let rec = &ledger.0["a"];
        assert_eq!(rec.pane_id, "w1:p1");
        assert_eq!(rec.tab_id.as_deref(), Some("w1:t1"));
        assert_eq!(rec.session_id.as_deref(), Some("session-a"));
        assert_eq!(rec.workspace, "w1");
        assert_eq!(rec.prompt.as_deref(), Some("start work"));
        assert!(rec.prompt_sent);
        assert!(
            humantime::parse_rfc3339(&rec.created).is_ok(),
            "{}",
            rec.created
        );
    }

    #[test]
    fn a_pasted_prompt_left_unsubmitted_is_submitted_again() {
        let herdr = herdr();
        herdr.swallow_enters(2);
        let mut ledger = MemLedger::default();

        run(&herdr, &mut ledger, &request("a")).unwrap();

        assert_eq!(herdr.prompts(), vec![("a".into(), "start work".into())]);
        assert_eq!(herdr.submits(), vec!["a", "a"]);
        assert_eq!(herdr.agent("a").unwrap().status, AgentStatus::Working);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_prompt_still_unsubmitted_after_three_more_enters_exits_unconfirmed_naming_the_member() {
        let herdr = herdr();
        herdr.swallow_enters(4);
        let mut ledger = MemLedger::default();

        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();

        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession session-a\nunsubmitted: a's prompt is still \
                 unsubmitted in its input box after 3 more Enters: press Enter in pane w1:p1"
                    .into(),
                UNCONFIRMED_EXIT
            )
        );
        assert_eq!(herdr.prompts().len(), 1);
        assert_eq!(herdr.submits().len(), 3);
        assert_eq!(herdr.tabs().len(), 1);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_dialog_the_prompt_opens_gets_no_enter_and_exits_unconfirmed() {
        let herdr = herdr();
        herdr.set_idle_on_prompt();
        herdr.set_screen_on_prompt("w1:p1", "Do you trust this folder?\n❯ 1. Yes\n  2. No\n");
        let mut ledger = MemLedger::default();

        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();

        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession session-a\nunsubmitted: a's prompt isn't \
                 confirmed submitted, and its input box doesn't show the prompt to press Enter \
                 on: check pane w1:p1"
                    .into(),
                UNCONFIRMED_EXIT
            )
        );
        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn a_fresh_member_that_finishes_its_prompt_inside_the_wait_is_confirmed_by_done() {
        let herdr = herdr();
        herdr.set_done_on_prompt();
        herdr.set_screen_on_prompt("w1:p1", "❯ Try \"fix lint errors\"\n");
        let mut ledger = MemLedger::default();

        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();

        assert_eq!(
            spawned.report("a"),
            ("tab w1:t1\npane w1:p1\nsession session-a".into(), 0)
        );
        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn a_herdr_error_checking_the_prompt_is_a_herdr_failure_not_unsubmitted() {
        let mut herdr = herdr();
        herdr.swallow_enters(1);
        herdr.fail_visible_text = true;
        let mut ledger = MemLedger::default();

        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();

        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession session-a\nherdr error: checking a's prompt was \
                 submitted: read a's pane w1:p1 for its prompt: pane read refused"
                    .into(),
                UNCONFIRMED_EXIT
            )
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn waits_for_the_session_of_an_agent_herdr_reports_ready_before_knowing_it() {
        let mut herdr = herdr();
        herdr.session_after_gets = 3;
        let mut ledger = MemLedger::default();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(
            spawned.report("a"),
            ("tab w1:t1\npane w1:p1\nsession session-a".into(), 0)
        );
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("session-a"));
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn waits_for_the_session_of_an_agent_idle_after_a_startup_dialog() {
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedThenIdle;
        herdr.session_after_gets = 3;
        let mut ledger = MemLedger::default();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(spawned.session_id.as_deref(), Some("session-a"));
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("session-a"));
    }

    #[test]
    fn a_session_still_unknown_at_the_ready_timeout_is_recorded_unknown() {
        let mut herdr = herdr();
        // Arrives after about 5s of polls, well past the 1s ready timeout.
        herdr.session_after_gets = 25;
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            ready_timeout: Duration::from_secs(1),
            ..request("a")
        };
        let spawned = run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession unknown\n\
                 warning: herdr reported no session within 1s; \
                 the Stop hook records it at the member's first stop"
                    .into(),
                0
            )
        );
        assert_eq!(ledger.0["a"].session_id, None);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_session_later_than_10s_stops_the_wait_short_of_the_ready_timeout() {
        let mut herdr = herdr();
        // Arrives after about 15s of polls: past the 10s cap, well inside the 60s ready timeout.
        herdr.session_after_gets = 75;
        let mut ledger = MemLedger::default();
        let started = Instant::now();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(spawned.session_id, None);
        assert!(
            spawned
                .report("a")
                .0
                .contains("warning: herdr reported no session within 10s")
        );
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_session_read_that_fails_then_works_gives_the_session() {
        let mut herdr = herdr();
        herdr.session_after_gets = 1;
        herdr.failed_gets_after_start = 1;
        let mut ledger = MemLedger::default();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(
            spawned.report("a"),
            ("tab w1:t1\npane w1:p1\nsession session-a".into(), 0)
        );
        assert_eq!(ledger.0["a"].session_id.as_deref(), Some("session-a"));
    }

    #[test]
    fn a_session_is_read_even_when_the_start_used_up_its_timeout() {
        let mut herdr = herdr();
        herdr.ready_without_session = true;
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            ready_timeout: Duration::ZERO,
            ..request("a")
        };
        let spawned = run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(spawned.session_id.as_deref(), Some("session-a"));
        assert_eq!(spawned.no_session, None);
    }

    #[test]
    fn session_reads_that_all_fail_keep_the_ready_agent_with_a_warning() {
        let mut herdr = herdr();
        herdr.session_after_gets = 1;
        herdr.agent_get_fails_after_start = true;
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            ready_timeout: Duration::from_secs(1),
            ..request("a")
        };
        let spawned = run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession unknown\n\
                 warning: could not read its session from herdr: herdr agent get a failed; \
                 the Stop hook records it at the member's first stop"
                    .into(),
                0
            )
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert_eq!(ledger.0["a"].session_id, None);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_start_the_mailbox_cannot_take_is_a_warning_not_a_failure() {
        let herdr = herdr();
        let mut ledger = crate::ledger::NoMailbox::default();
        let spawned = spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &request("a"),
            Some("w1"),
            None,
        )
        .unwrap();
        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession session-a\n\
                 warning: no start entry in its mailbox: disk full"
                    .into(),
                0
            )
        );
        assert!(ledger.0.0["a"].prompt_sent);
    }

    #[test]
    fn records_herdrs_socket_and_marks_the_start_in_the_mailbox() {
        for startup in [Startup::Ready, Startup::BlockedForever] {
            let mut herdr = herdr();
            herdr.startup = startup;
            let mut ledger = MemLedger::default();
            run(&herdr, &mut ledger, &request("a")).unwrap();
            assert_eq!(
                ledger.0["a"].socket.as_deref(),
                Some(Path::new(crate::herdr::fake::FAKE_SOCKET))
            );
            assert_eq!(ledger.1, ["a"]);
        }
    }

    #[test]
    fn an_agent_blocked_at_startup_that_turns_idle_gets_the_prompt() {
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedThenIdle;
        let mut ledger = MemLedger::default();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert!(!spawned.blocked);
        assert_eq!(herdr.prompts().len(), 1);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn an_agent_still_blocked_at_the_timeout_is_kept_and_recorded_unprompted() {
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedForever;
        let mut ledger = MemLedger::default();
        let spawned = run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(
            spawned.report("a"),
            (
                "tab w1:t1\npane w1:p1\nsession unknown\n\
                 blocked: answer it in pane w1:p1, then run loopherd prompt a"
                    .into(),
                3
            )
        );
        assert!(herdr.prompts().is_empty());
        assert_eq!(herdr.tabs().len(), 1);
        let rec = &ledger.0["a"];
        assert!(!rec.prompt_sent);
        assert_eq!(rec.tab_id.as_deref(), Some("w1:t1"));
        assert_eq!(rec.prompt.as_deref(), Some("start work"));
    }

    #[test]
    #[cfg(unix)]
    fn a_failed_start_closes_the_tab_keeps_the_worktree_and_records_nothing() {
        for startup in [Startup::Fails, Startup::Hangs] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let mut herdr = herdr();
            herdr.startup = startup;
            let mut ledger = MemLedger::default();
            let req = SpawnRequest {
                repo,
                worktree: Some("feat/new".into()),
                ..request("a")
            };
            let err = run(&herdr, &mut ledger, &req).unwrap_err();
            assert!(format!("{err:#}").starts_with("start: "), "{err:#}");
            assert!(herdr.tabs().is_empty(), "{startup:?}");
            assert!(root.path().join("proj/worktrees/feat-new").is_dir());
            assert!(ledger.0.is_empty());
            assert!(ledger.1.is_empty());
        }
    }

    #[test]
    fn waits_for_a_new_tabs_shell_prompt_before_starting_claude() {
        let mut herdr = herdr();
        herdr.new_tab_prompt_after = Some(3);
        let mut ledger = MemLedger::default();
        run(&herdr, &mut ledger, &request("a")).unwrap();
        assert_eq!(herdr.started().len(), 1);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_short_ready_timeout_leaves_the_shell_its_own_time_to_reach_its_prompt() {
        let mut herdr = herdr();
        herdr.new_tab_prompt_after = Some(3);
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            ready_timeout: Duration::from_millis(20),
            ..request("a")
        };
        run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(herdr.started().len(), 1);
    }

    #[test]
    fn a_shell_that_never_reaches_its_prompt_is_a_start_failure_that_closes_the_tab() {
        let mut herdr = herdr();
        herdr.new_tab_prompt_after = None;
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            shell_timeout: Duration::from_millis(20),
            ..request("a")
        };
        let err = run(&herdr, &mut ledger, &req).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "start: pane w1:p1 shell not at its prompt after 20ms"
        );
        assert!(herdr.started().is_empty());
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn a_failed_tab_creation_names_the_step() {
        let mut herdr = herdr();
        herdr.fail_create_tab = true;
        let mut ledger = MemLedger::default();
        let err = run(&herdr, &mut ledger, &request("a")).unwrap_err();
        assert!(format!("{err:#}").starts_with("tab: "), "{err:#}");
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn without_a_prompt_the_agent_is_recorded_as_unprompted() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            prompt: None,
            ..request("a")
        };
        let spawned = run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(spawned.report("a").1, 0);
        assert!(herdr.prompts().is_empty());
        assert!(!ledger.0["a"].prompt_sent);
    }

    const BUILT_INS: &str = "{name}|{branch}|{worktree}|{pane}|{{x}}";

    #[test]
    #[cfg(unix)]
    fn the_prompt_gets_name_branch_worktree_and_pane() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo,
            worktree: Some("feat/new".into()),
            prompt: Some(BUILT_INS.into()),
            ..request("a")
        };
        run(&herdr, &mut ledger, &req).unwrap();
        let wt = root.path().join("proj/worktrees/feat-new");
        let rendered = format!("a|feat/new|{}|w1:p1|{{x}}", wt.display());
        assert_eq!(herdr.prompts(), vec![("a".into(), rendered.clone())]);
        assert_eq!(ledger.0["a"].prompt, Some(rendered));
    }

    #[test]
    fn without_a_worktree_branch_is_empty_and_worktree_is_the_repo() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            prompt: Some(BUILT_INS.into()),
            ..request("a")
        };
        run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(herdr.prompts()[0].1, "a||/src/repo|w1:p1|{x}");
    }

    #[test]
    fn a_blocked_agent_is_recorded_with_the_rendered_prompt() {
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedForever;
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            prompt: Some("I am {name} in {pane}".into()),
            ..request("a")
        };
        run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(ledger.0["a"].prompt.as_deref(), Some("I am a in w1:p1"));
    }

    #[test]
    fn a_member_in_no_herd_pings_the_shepherd_that_spawned_it_else_the_default() {
        for (adder, pinged) in [
            (Some("shepherd-caelum"), "ping shepherd-caelum"),
            (None, "ping shepherd"),
        ] {
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            let req = SpawnRequest {
                prompt: Some("ping {shepherd}".into()),
                shepherd: adder.map(str::to_string),
                ..request("a")
            };
            run(&herdr, &mut ledger, &req).unwrap();
            assert_eq!(herdr.prompts()[0].1, pinged);
        }
    }

    #[test]
    fn spawn_records_no_herd_or_template() {
        let mut ledger = MemLedger::default();
        run(&herdr(), &mut ledger, &request("a")).unwrap();
        assert_eq!(ledger.0["a"].herd, None);
        assert_eq!(ledger.0["a"].template, None);
    }

    fn member_of() -> MemberOf {
        MemberOf {
            herd: "prs".into(),
            template: Some("pr".into()),
            params: vec![("number".into(), "1050".into())],
            values: vec![],
            role: None,
            attended: None,
            no_slot: false,
            fold: false,
            started_by: None,
        }
    }

    #[test]
    fn a_herd_member_gets_its_params_and_herd_in_the_prompt_and_ledger() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            prompt: Some("{name} {herd} {number}".into()),
            member_of: Some(member_of()),
            ..request("a")
        };
        run(&herdr, &mut ledger, &req).unwrap();
        assert_eq!(herdr.prompts()[0].1, "a prs 1050");
        assert_eq!(ledger.0["a"].herd.as_deref(), Some("prs"));
        assert_eq!(ledger.0["a"].template.as_deref(), Some("pr"));
    }

    #[test]
    fn a_named_shepherds_spawn_records_it_on_a_member_in_no_herd_only() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let by = |name: &str, member_of: Option<MemberOf>| SpawnRequest {
            shepherd: Some("shepherd-prs".into()),
            member_of,
            ..request(name)
        };
        run(&herdr, &mut ledger, &by("solo", None)).unwrap();
        run(&herdr, &mut ledger, &by("a", Some(member_of()))).unwrap();
        run(&herdr, &mut ledger, &request("plain")).unwrap();

        assert_eq!(ledger.0["solo"].shepherd.as_deref(), Some("shepherd-prs"));
        assert_eq!(ledger.0["a"].shepherd, None, "its herd names its shepherd");
        assert_eq!(ledger.0["plain"].shepherd, None);
    }

    #[test]
    fn stats_shows_both_runs_of_a_name_spawned_over_while_retired_but_unreleased() {
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            member_of: Some(member_of()),
            ..request("a")
        };
        run(&herdr(), &mut ledger, &req).unwrap();
        let first = ledger.0.get_mut("a").unwrap();
        first.created = "2026-11-01T00:00:00Z".into();
        first.retired = true;
        first.retired_at = Some("2026-11-02T00:00:00Z".into());

        run(&herdr(), &mut ledger, &req).unwrap();

        let reports = tempfile::tempdir().unwrap();
        let query = crate::stats::Query {
            herd: None,
            gates: None,
            window: crate::usage::Window::default(),
            now: SystemTime::now(),
            claude_dir: None,
        };
        let (herds, _) = crate::stats::stats(
            &ledger,
            &crate::report::FileMailboxes::at(reports.path()),
            &query,
        )
        .unwrap();
        let retired: Vec<_> = herds[0]
            .retired
            .iter()
            .map(|r| (r.name.as_str(), r.started.as_str(), r.total_secs))
            .collect();
        assert_eq!(retired, [("a", "2026-11-01T00:00:00Z", Some(86_400))]);
        let open: Vec<_> = herds[0].open.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(open, ["a"]);
    }

    #[test]
    fn params_are_not_placeholders_outside_a_herd() {
        let req = SpawnRequest {
            prompt: Some("{herd} {number}".into()),
            ..request("a")
        };
        let err = run(&herdr(), &mut MemLedger::default(), &req).unwrap_err();
        assert_eq!(format!("{err:#}"), "prompt: unknown placeholder {herd}");
    }

    #[test]
    fn an_invalid_prompt_template_fails_before_anything_is_created() {
        for (prompt, message) in [
            ("hi {nmae}", "prompt: unknown placeholder {nmae}"),
            ("hi {name", "prompt: unclosed placeholder {name"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            let req = SpawnRequest {
                repo,
                worktree: Some("feat/new".into()),
                prompt: Some(prompt.into()),
                ..request("a")
            };
            let err = run(&herdr, &mut ledger, &req).unwrap_err();
            assert_eq!(format!("{err:#}"), message);
            assert!(herdr.tabs().is_empty());
            assert!(!root.path().join("proj/worktrees").exists());
            assert!(ledger.0.is_empty());
        }
    }

    #[test]
    fn an_empty_prompt_fails_before_anything_is_created() {
        for (prompt, message) in [
            (Prompt::from(""), "prompt: --prompt is empty"),
            (
                Prompt {
                    source: "--prompt-file p.md".into(),
                    text: " \n\t".into(),
                },
                "prompt: --prompt-file p.md is empty",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            // A clash on the name would surface if herdr were asked first.
            let herdr = herdr().with_agent("a");
            let mut ledger = MemLedger::default();
            let req = SpawnRequest {
                repo,
                worktree: Some("feat/new".into()),
                prompt: Some(prompt),
                ..request("a")
            };
            let err = run(&herdr, &mut ledger, &req).unwrap_err();
            assert_eq!(format!("{err:#}"), message);
            assert!(herdr.tabs().is_empty());
            assert!(!root.path().join("proj/worktrees").exists());
            assert!(ledger.0.is_empty());
        }
    }

    #[test]
    fn a_prompt_that_renders_empty_closes_the_tab_and_records_nothing() {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            prompt: Some(" {branch} ".into()),
            ..request("a")
        };
        let err = run(&herdr, &mut ledger, &req).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "prompt: --prompt is empty once rendered"
        );
        assert!(herdr.tabs().is_empty());
        assert!(herdr.prompts().is_empty());
        assert!(ledger.0.is_empty());
    }
}
