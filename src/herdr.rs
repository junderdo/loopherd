//! herdr, reached only through the [`Herdr`] trait.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::private_names;

pub mod events;
#[cfg(test)]
pub mod fake;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentStatus::Idle => "idle",
            AgentStatus::Working => "working",
            AgentStatus::Blocked => "blocked",
            AgentStatus::Done => "done",
            AgentStatus::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub name: Option<String>,
    pub pane_id: String,
    pub tab_id: String,
    pub status: AgentStatus,
    pub session_id: Option<String>,
    /// herdr is still launching or resuming it.
    pub launch_pending: bool,
    pub cwd: Option<PathBuf>,
    /// The terminal title, without the spinner glyph herdr strips.
    pub title: Option<String>,
    /// A sidebar label some reporter set in place of the agent's name.
    pub display_agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub id: String,
    pub label: String,
}

/// A process in a pane's foreground, as `pane process-info` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ForegroundProcess {
    /// The kernel's short name for it (comm), which herdr always sends.
    #[serde(default)]
    pub name: String,
    /// Empty when herdr leaves it out, as for a process in state D, Z or X.
    #[serde(default)]
    pub argv: Vec<String>,
}

/// The pids `pane process-info` gives for a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePids {
    pub shell: Option<u32>,
    pub foreground: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub id: String,
    pub tab_id: String,
    pub workspace_id: String,
    pub cwd: Option<PathBuf>,
    /// A plugin pane's manifest title, or a name the human gave the pane.
    pub label: Option<String>,
}

impl Pane {
    /// Whether the pane's cwd is `dir`, however either path is spelled.
    /// Falls back to an exact comparison when either can't be canonicalized.
    pub fn is_in(&self, dir: &Path) -> bool {
        let Some(cwd) = &self.cwd else {
            return false;
        };
        match (cwd.canonicalize(), dir.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => cwd == dir,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTab {
    pub tab_id: String,
    pub pane_id: String,
}

/// A herdr plugin as `herdr plugin list` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub enabled: bool,
    pub version: String,
    /// The directory `herdr plugin link` registered; `None` when installed.
    pub linked: Option<PathBuf>,
    /// The GitHub `owner/repo` it was installed from, as typed.
    pub repo: Option<String>,
    /// The ref `herdr plugin install --ref` pinned it to, which
    /// `herdr plugin update` refetches and never leaves.
    pub pinned: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    Ready(Agent),
    /// herdr saw an approval or question dialog during startup.
    Blocked,
}

/// herdr refused a prompt because the agent isn't its pane's foreground
/// process yet, as while a resumed Claude boots in its shell.
#[derive(Debug)]
pub struct AgentNotReady;

impl std::fmt::Display for AgentNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the agent isn't running in its pane yet")
    }
}

impl std::error::Error for AgentNotReady {}

/// herdr refused a prompt because the agent waits on a dialog; it typed nothing.
#[derive(Debug)]
pub struct AgentBlocked;

impl std::fmt::Display for AgentBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the agent is blocked on a dialog")
    }
}

impl std::error::Error for AgentBlocked {}

/// How herdr answered `agent rename`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Renamed {
    Done,
    /// Another agent holds the name; herdr's message names its pane.
    Taken(String),
    /// The agent's managed start is still pending, which refuses every rename.
    LaunchPending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Reached,
    TimedOut,
}

pub trait Herdr {
    fn workspaces(&self) -> Result<Vec<Workspace>>;
    fn agents(&self) -> Result<Vec<Agent>>;
    /// [`Herdr::agents`], or `None` once `timeout` passes, as with a wedged server.
    fn agents_within(&self, timeout: Duration) -> Result<Option<Vec<Agent>>>;
    fn agent(&self, name: &str) -> Result<Agent>;
    fn tabs_in(&self, workspace_id: &str) -> Result<Vec<Tab>>;
    fn panes_in(&self, workspace_id: &str) -> Result<Vec<Pane>>;
    /// Fails with [`events::PaneNotFound`] only when herdr says no such pane exists.
    fn pane(&self, pane_id: &str) -> Result<Pane>;
    /// The active tab of the workspace the human's client shows, if herdr knows one.
    fn visible_tab(&self) -> Result<Option<String>>;
    /// The shell is alone in the foreground and has drawn its prompt: no
    /// command, editor, agent, or rc file running.
    fn at_shell_prompt(&self, pane_id: &str) -> Result<bool>;
    /// The pid of the shell herdr started in `pane_id`, if it has one yet.
    /// Fails with [`events::PaneNotFound`] for a pane herdr hasn't started,
    /// as one restored to resume its agent once a client attaches.
    fn shell_pid(&self, pane_id: &str) -> Result<Option<u32>>;
    /// The pids of `pane_id`'s shell and foreground, or `None` once `timeout`
    /// passes, as with a wedged server. Fails as [`Herdr::shell_pid`] does.
    fn pane_pids_within(&self, pane_id: &str, timeout: Duration) -> Result<Option<PanePids>>;
    /// The processes in `pane_id`'s foreground. Read-only. Fails with
    /// [`events::PaneNotFound`] when herdr has no such pane, or none running yet.
    fn foreground_processes(&self, pane_id: &str) -> Result<Vec<ForegroundProcess>>;
    /// The pane's visible screen as plain text. Read-only.
    fn visible_text(&self, pane_id: &str) -> Result<String>;
    /// The agent in `pane_id`'s last `lines` lines of output, unwrapped, as plain text. Read-only.
    fn recent_text(&self, pane_id: &str, lines: usize) -> Result<String>;
    /// Creates a tab without focusing it, its shell given `env` over the
    /// herdr server's environment.
    fn create_tab(
        &self,
        workspace_id: &str,
        cwd: &Path,
        label: &str,
        env: &[(&str, &str)],
    ) -> Result<NewTab>;
    fn close_tab(&self, tab_id: &str) -> Result<()>;
    /// Splits `pane_id` with a new shell pane on `side` taking `share` of the
    /// split, leaving focus where it was, with `env` set for its shell.
    /// Returns the new pane's ID.
    fn split(
        &self,
        pane_id: &str,
        side: Side,
        share: f64,
        cwd: &Path,
        env: &[(&str, &str)],
    ) -> Result<String>;
    fn close_pane(&self, pane_id: &str) -> Result<()>;
    /// Moves `pane_id`, keeping its ID and process, without focusing it or
    /// its tab; herdr closes a tab the move empties.
    fn move_pane(&self, pane_id: &str, to: MoveTo) -> Result<Moved>;
    /// Swaps `pane_id` into `target`'s place, the split's share staying with
    /// the slot, leaving focus where it was.
    fn swap_into(&self, pane_id: &str, target: &str) -> Result<()>;
    /// Starts a Claude agent named `name` in `pane_id`.
    fn start_claude(
        &self,
        name: &str,
        pane_id: &str,
        timeout: Duration,
        args: &[String],
    ) -> Result<StartOutcome>;
    fn wait(&self, name: &str, until: &[AgentStatus], timeout: Duration) -> Result<WaitOutcome>;
    /// Submits `text` without waiting for the agent's turn. Fails with
    /// [`AgentNotReady`], sending nothing, while the agent isn't running, and
    /// with [`AgentBlocked`], sending nothing, while it waits on a dialog.
    fn prompt(&self, name: &str, text: &str) -> Result<()>;
    /// Presses Enter in the agent's input box, submitting whatever it holds.
    fn submit(&self, name: &str) -> Result<()>;
    /// Brings the agent in `pane_id` to the front of the human's herdr client.
    fn focus(&self, pane_id: &str) -> Result<()>;
    /// The pane the human's herdr client has focused, if any.
    fn focused_pane(&self) -> Result<Option<String>>;
    /// Brings the loopherd plugin pane `pane_id` to the front, switching tab
    /// and workspace. Refused for a pane that isn't a plugin's.
    fn focus_plugin_pane(&self, pane_id: &str) -> Result<()>;
    /// Shows `label` in place of the Claude's name in `pane_id`'s sidebar row,
    /// or clears it. Display-only: herdr's status for the pane is unchanged.
    fn label_pane(&self, pane_id: &str, label: Option<&str>) -> Result<()>;
    /// Names the agent in `pane_id` `name`; renaming it to the name it has succeeds.
    fn rename_agent(&self, pane_id: &str, name: &str) -> Result<Renamed>;
    /// Opens the loopherd plugin's pane `entrypoint` at `placement` with `env`
    /// set for its process. A popup is refused while another herdr modal is open.
    fn open_plugin_pane(
        &self,
        entrypoint: &str,
        placement: &Placement,
        env: &[(&str, &str)],
    ) -> Result<Landed>;
    /// The plugin `id` in the reached herdr's registry; `None` when neither
    /// installed nor linked. Gives up after `timeout`.
    fn plugin(&self, id: &str, timeout: Duration) -> Result<Option<Plugin>>;
    /// The socket of the herdr these calls reach: the one herdr reports.
    /// When herdr can't be asked, `$HERDR_SOCKET_PATH`, and on Windows where
    /// herdr would put it; `None` when that leaves nothing.
    fn socket(&self) -> Option<PathBuf>;
    /// What [`Herdr::socket`] gives when herdr can't be asked, without asking
    /// it: for a caller that must not wait on a herdr that just failed.
    fn unasked_socket(&self) -> Option<PathBuf>;
    /// The server as `herdr status server` reports it, giving up after `timeout`.
    fn server(&self, timeout: Duration) -> Result<Server>;
    /// The session Claude's `session` lives on in: herdr goes on listing an
    /// agent under the session Claude continued from.
    fn live_session(&self, session: &str) -> String;
}

/// Where a plugin pane opens.
#[derive(Debug, Clone, PartialEq)]
pub enum Placement {
    /// As the plugin's manifest declares it.
    Manifest,
    /// Split off `pane` on `side`, the new pane taking `share` of the split,
    /// at most half. Focus moves to the new pane only when `focus` is set;
    /// otherwise it stays where it was, as far as herdr allows.
    Split {
        pane: String,
        side: Side,
        share: f64,
        focus: bool,
    },
}

/// Where an opened plugin pane ended up.
#[derive(Debug, Clone, PartialEq)]
pub enum Landed {
    AsPlaced,
    /// Split right of or below its target and never swapped left or above,
    /// herdr naming no new pane to swap, for the reason given.
    Unswapped(String),
}

/// The side of its target a split's new pane takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

impl Side {
    /// herdr splits only right or down, so a pane left of or above its
    /// target opens on the far side, then swaps with it.
    fn direction(self) -> &'static str {
        match self {
            Side::Left | Side::Right => "right",
            Side::Above | Side::Below => "down",
        }
    }

    pub(crate) fn swaps(self) -> bool {
        matches!(self, Side::Left | Side::Above)
    }
}

/// herdr's `--ratio` for a pane on `side` of its target taking `share`: the
/// target's share, which a swap hands to the pane.
fn target_ratio(side: Side, share: f64) -> Result<String> {
    if !(share > 0.0 && share < 1.0) {
        bail!("a split pane's share must be between 0 and 1, not {share}");
    }
    Ok(match side.swaps() {
        true => share,
        false => 1.0 - share,
    }
    .to_string())
}

/// Where [`Herdr::move_pane`] puts a pane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MoveTo<'a> {
    /// A new tab of its own, in the background.
    NewTab,
    /// Into `target`'s tab, `tab`, split right of or below it as `side` runs,
    /// with the ratio that leaves it `share` once a pane bound left or above swaps.
    Beside {
        target: &'a str,
        tab: &'a str,
        side: Side,
        share: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    Changed,
    /// herdr left the pane where it was, for the reason it gave.
    Unchanged(String),
}

/// Moves `pane_id` beside `target` on `side`, taking `share` of the split,
/// keeping its process, with focus in their tab on `target`. A failure
/// says which step it reached, its error naming that step.
pub fn dock(
    herdr: &dyn Herdr,
    pane_id: &str,
    target: &str,
    side: Side,
    share: f64,
) -> std::result::Result<(), DockFailed> {
    let failed = |at: DockStep| move |error| DockFailed { at, error };
    let moved = |to: MoveTo, step: String| -> Result<()> {
        match herdr.move_pane(pane_id, to).context(step.clone())? {
            Moved::Changed => Ok(()),
            Moved::Unchanged(reason) => {
                bail!(
                    "{step}: herdr left it where it was ({reason}{})",
                    hint(&reason)
                )
            }
        }
    };
    // Looked up before the pane leaves: failing after would strand it in a tab of its own.
    let tab = target_ratio(side, share)
        .and_then(|_| herdr.pane(target))
        .with_context(|| format!("dock {pane_id} beside {target}"))
        .map_err(failed(DockStep::MoveOut))?
        .tab_id;
    // herdr won't re-dock a pane within its own tab, so it leaves through a tab of its own.
    moved(
        MoveTo::NewTab,
        format!("move {pane_id} out to a tab of its own"),
    )
    .map_err(failed(DockStep::MoveOut))?;
    let beside = MoveTo::Beside {
        target,
        tab: &tab,
        side,
        share,
    };
    moved(beside, format!("move {pane_id} back beside {target}"))
        .map_err(failed(DockStep::MoveBack))?;
    if side.swaps() {
        herdr
            .swap_into(pane_id, target)
            .with_context(|| format!("swap {pane_id} to the {side:?} of {target}"))
            .map_err(failed(DockStep::Swap))?;
    }
    Ok(())
}

/// The step of [`dock`] that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockStep {
    /// The pane is where it was.
    MoveOut,
    /// The pane may be left in a tab of its own.
    MoveBack,
    /// The pane is beside the target, on the side opposite the one asked for.
    Swap,
}

#[derive(Debug)]
pub struct DockFailed {
    pub at: DockStep,
    pub error: anyhow::Error,
}

/// What the human can do about a move herdr refused for `reason`.
fn hint(reason: &str) -> &'static str {
    match reason {
        "zoomed_tab" => "; unzoom the tab and try again",
        _ => "",
    }
}

/// How to resize a split's target after a split, which opens at half, so
/// the new pane gets `share`: the direction toward the new pane and the
/// amount. Only shrinking the new pane is supported: growing it means moving
/// the target's far edge, an outer divider when the target sits in a split.
pub fn split_resize(side: Side, share: f64) -> Result<(&'static str, f64)> {
    if !(0.0..=0.5).contains(&share) {
        bail!("a split pane's share must be at most half, not {share}");
    }
    let toward_new = match side {
        Side::Left => "left",
        Side::Right => "right",
        Side::Above => "up",
        Side::Below => "down",
    };
    Ok((toward_new, 0.5 - share))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Server {
    /// No `herdr` on PATH.
    Missing,
    /// The status probe outlived its deadline, as with a wedged server.
    NoAnswer {
        socket: Option<PathBuf>,
    },
    NotRunning {
        socket: Option<PathBuf>,
    },
    Running {
        socket: Option<PathBuf>,
        version: Option<String>,
    },
}

/// Polls until `pane_id`'s shell is at its prompt. A new tab's shell takes a
/// moment to get there, and `agent start` refuses a pane that isn't.
pub fn wait_for_shell_prompt(
    herdr: &dyn Herdr,
    pane_id: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !herdr.at_shell_prompt(pane_id)? {
        if Instant::now() >= deadline {
            bail!(
                "pane {pane_id} shell not at its prompt after {}",
                humantime::format_duration(timeout)
            );
        }
        std::thread::sleep(poll);
    }
    Ok(())
}

const SESSION_POLL: Duration = Duration::from_millis(200);
/// How long a ready agent's session gets to show in herdr, within its start timeout.
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait for the session of an agent just ready, whose start may
/// take until `start_deadline`.
pub fn session_limit(start_deadline: Instant) -> Duration {
    start_deadline
        .saturating_duration_since(Instant::now())
        .min(SESSION_TIMEOUT)
}

/// Why a ready agent has no session, as the last read of it went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoSession {
    NotShown { within: Duration },
    Unread(String),
}

impl std::fmt::Display for NoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            NoSession::NotShown { within } => write!(
                f,
                "herdr reported no session within {}s",
                within.as_millis().div_ceil(1000).max(1)
            ),
            NoSession::Unread(error) => {
                write!(f, "could not read its session from herdr: {error}")
            }
        }
    }
}

/// herdr can call an agent ready a moment before Claude's SessionStart hook
/// has told it the agent's session id, so poll for it until `limit` after
/// `began`, reading at least once. Several waits that share `began` take the
/// longest limit in all. Without herdr's Claude integration it never comes,
/// and failed reads must not fail a start whose agent is ready, so either
/// gives the agent as last read and why it has no session.
pub fn wait_for_session(
    herdr: &dyn Herdr,
    name: &str,
    mut agent: Agent,
    began: Instant,
    limit: Duration,
) -> (Agent, Option<NoSession>) {
    while agent.session_id.is_none() {
        let unread = match herdr.agent(name) {
            Ok(read) => {
                agent = read;
                None
            }
            Err(e) => Some(NoSession::Unread(format!("{e:#}"))),
        };
        if agent.session_id.is_some() {
            break;
        }
        let left = limit.saturating_sub(began.elapsed());
        if left.is_zero() {
            let why = unread.unwrap_or(NoSession::NotShown { within: limit });
            return (agent, Some(why));
        }
        std::thread::sleep(SESSION_POLL.min(left));
    }
    (agent, None)
}

/// How long herdr gets to answer a socket request.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// herdr's longest `agent start --timeout`.
const MAX_START_TIMEOUT: Duration = Duration::from_millis(300_000);

/// The `herdr` to run: PATH's, else `HERDR_BIN_PATH`, which herdr sets for
/// the plugin commands its server runs, a server whose PATH may lack herdr.
pub fn program() -> PathBuf {
    if crate::on_path("herdr").is_some() {
        return "herdr".into();
    }
    std::env::var_os("HERDR_BIN_PATH")
        .filter(|path| !path.is_empty())
        .map_or_else(|| "herdr".into(), PathBuf::from)
}

/// The `herdr` CLI. It talks to whichever session its environment points at.
pub struct CliHerdr;

impl CliHerdr {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(program());
        cmd.args(args)
            .current_dir(crate::dirs::lasting(crate::dirs::env));
        cmd
    }

    fn call(&self, args: &[&str]) -> Result<std::result::Result<Value, ApiError>> {
        let out = self
            .command(args)
            .output()
            .with_context(|| format!("run herdr {}", private_names::command(args, 2)))?;
        reply(args, out)
    }

    fn call_ok(&self, args: &[&str]) -> Result<Value> {
        ok_reply(args, self.call(args)?)
    }

    /// [`Self::call_ok`] for a pane, failing with [`events::PaneNotFound`]
    /// when herdr has no such pane, or none running yet.
    fn call_pane(&self, args: &[&str]) -> Result<Value> {
        pane_reply(args, self.call(args)?)
    }

    /// Swaps a pane just split off `target` into its place, focusing the new
    /// pane only when `focus_new` is set.
    fn swap(&self, target: &str, new: &str, focus_new: bool) -> Result<()> {
        let (in_tab, human) = match focus_new {
            true => (None, None),
            false => (
                self.call_ok(&["pane", "layout", "--pane", target])
                    .ok()
                    .and_then(|r| r["layout"]["focused_pane_id"].as_str().map(String::from)),
                self.focused_pane().ok().flatten(),
            ),
        };
        // herdr's swap focuses its source and brings that pane's tab forward.
        let (source, other) = match focus_new {
            true => (new, target),
            false => (target, new),
        };
        let args = [
            "pane",
            "swap",
            "--source-pane",
            source,
            "--target-pane",
            other,
        ];
        let swap = &self.call_ok(&args)?["swap"];
        // herdr answers success for a swap it didn't make.
        if swap["changed"].as_bool() != Some(true) {
            let reason = swap["reason"].as_str().unwrap_or("no reason given");
            bail!("herdr pane swap left {source} and {other} in place ({reason})");
        }
        // The human's pane last, as the swap brought the target's tab forward.
        let mut refocus: Vec<String> = in_tab.into_iter().collect();
        refocus.extend(human.filter(|h| !refocus.contains(h)));
        for pane in refocus.iter().filter(|p| *p != source) {
            // Best effort: the layout is right whether or not focus goes back.
            let _ = self.focus_pane(pane);
        }
        Ok(())
    }

    /// Focuses `pane` over herdr's socket, the CLI's `pane focus` only
    /// moving to a neighbor.
    fn focus_pane(&self, pane: &str) -> Result<()> {
        let socket = self.socket().context("herdr named no socket")?;
        let request = serde_json::json!({
            "id": "loopherd",
            "method": "pane.focus",
            "params": {"pane_id": pane},
        });
        let (line, _) = events::call(&socket, &request, SOCKET_TIMEOUT)?;
        let reply: Value =
            serde_json::from_str(&line).with_context(|| MalformedReply("pane.focus".into()))?;
        match reply["error"]["code"].as_str() {
            Some(code) => bail!("herdr refused pane.focus {pane}: {code}"),
            None => Ok(()),
        }
    }

    fn call_ok_within(&self, args: &[&str], timeout: Duration) -> Result<Value> {
        let ran = crate::shell::run_within(&mut self.command(args), timeout)
            .with_context(|| format!("run herdr {}", private_names::command(args, 2)))?;
        let Some(out) = ran else {
            bail!(
                "herdr didn't answer {} within {}",
                args[..2].join(" "),
                humantime::format_duration(timeout)
            );
        };
        ok_reply(args, reply(args, out)?)
    }
}

/// [`ok_reply`] for a pane, failing with [`events::PaneNotFound`] when herdr
/// has no such pane, or none running yet.
fn pane_reply(args: &[&str], reply: std::result::Result<Value, ApiError>) -> Result<Value> {
    match reply {
        Err(e) if e.code == "pane_not_found" => Err(anyhow::Error::new(events::PaneNotFound)
            .context(format!(
                "herdr {}: {}",
                args[..2].join(" "),
                private_names::quoted(&e.message)
            ))),
        reply => ok_reply(args, reply),
    }
}

fn ok_reply(args: &[&str], reply: std::result::Result<Value, ApiError>) -> Result<Value> {
    reply.map_err(|e| {
        anyhow!(
            "herdr {}: {} ({})",
            args[..2].join(" "),
            private_names::quoted(&e.message),
            e.code
        )
    })
}

fn reply(args: &[&str], out: std::process::Output) -> Result<std::result::Result<Value, ApiError>> {
    if out.status.success() {
        let json: Value = serde_json::from_slice(&out.stdout)
            .with_context(|| MalformedReply(private_names::command(args, 2)))?;
        return Ok(Ok(json["result"].clone()));
    }
    let parsed = [&out.stderr, &out.stdout]
        .into_iter()
        .find_map(|bytes| serde_json::from_slice::<ErrorEnvelope>(bytes).ok());
    match parsed {
        Some(env) => Ok(Err(env.error)),
        None => bail!(
            "herdr {} failed: {}",
            private_names::command(args, 2),
            private_names::output(&out.stderr)
        ),
    }
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: ApiError,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    code: String,
    message: String,
}

#[derive(Deserialize)]
struct AgentJson {
    name: Option<String>,
    pane_id: String,
    tab_id: String,
    agent_status: AgentStatus,
    agent_session: Option<SessionJson>,
    #[serde(default)]
    launch_pending: Option<bool>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    terminal_title: Option<String>,
    #[serde(default)]
    terminal_title_stripped: Option<String>,
    #[serde(default)]
    display_agent: Option<String>,
}

#[derive(Deserialize)]
struct PaneJson {
    pane_id: String,
    tab_id: String,
    workspace_id: String,
    cwd: Option<PathBuf>,
    label: Option<String>,
}

impl From<PaneJson> for Pane {
    fn from(p: PaneJson) -> Self {
        Pane {
            id: p.pane_id,
            tab_id: p.tab_id,
            workspace_id: p.workspace_id,
            cwd: p.cwd,
            label: p.label,
        }
    }
}

#[derive(Deserialize)]
struct PluginJson {
    plugin_id: String,
    enabled: bool,
    version: String,
    plugin_root: PathBuf,
    source: PluginSourceJson,
}

#[derive(Deserialize)]
struct PluginSourceJson {
    kind: String,
    owner: Option<String>,
    repo: Option<String>,
    requested_ref: Option<String>,
}

#[derive(Deserialize)]
struct SessionJson {
    value: String,
}

impl From<AgentJson> for Agent {
    fn from(a: AgentJson) -> Self {
        Agent {
            name: a.name,
            pane_id: a.pane_id,
            tab_id: a.tab_id,
            status: a.agent_status,
            session_id: a.agent_session.map(|s| s.value),
            launch_pending: a.launch_pending.unwrap_or(false),
            cwd: a.cwd,
            title: a.terminal_title_stripped.or(a.terminal_title),
            display_agent: a.display_agent,
        }
    }
}

/// herdr answered, but not in a shape loopherd understands: unlike a failed
/// call, retrying or starting the server won't help. Find it with
/// `anyhow::Error::downcast_ref`.
#[derive(Debug)]
pub struct MalformedReply(pub String);

impl std::fmt::Display for MalformedReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "parse herdr {} output", self.0)
    }
}

fn parse<T: serde::de::DeserializeOwned>(value: &Value, what: &str) -> Result<T> {
    T::deserialize(value).map_err(|e| match private_names::is_answering() {
        // It may quote a value of any agent's, in words of its own.
        true => anyhow::Error::msg(MalformedReply(what.into())),
        false => anyhow::Error::new(e).context(MalformedReply(what.into())),
    })
}

fn millis(d: Duration) -> String {
    d.as_millis().max(1).to_string()
}

impl Herdr for CliHerdr {
    fn workspaces(&self) -> Result<Vec<Workspace>> {
        #[derive(Deserialize)]
        struct Ws {
            workspace_id: String,
            label: String,
        }
        let result = self.call_ok(&["workspace", "list"])?;
        let list: Vec<Ws> = parse(&result["workspaces"], "workspace list")?;
        Ok(list
            .into_iter()
            .map(|w| Workspace {
                id: w.workspace_id,
                label: w.label,
            })
            .collect())
    }

    fn agents(&self) -> Result<Vec<Agent>> {
        let result = self.call_ok(&["agent", "list"])?;
        let list: Vec<AgentJson> = parse(&result["agents"], "agent list")?;
        Ok(list.into_iter().map(Agent::from).collect())
    }

    fn agents_within(&self, timeout: Duration) -> Result<Option<Vec<Agent>>> {
        let args = ["agent", "list"];
        let mut command = self.command(&args);
        let Some(out) =
            crate::shell::run_within(&mut command, timeout).context("run herdr agent list")?
        else {
            return Ok(None);
        };
        let result = ok_reply(&args, reply(&args, out)?)?;
        let list: Vec<AgentJson> = parse(&result["agents"], "agent list")?;
        Ok(Some(list.into_iter().map(Agent::from).collect()))
    }

    fn agent(&self, name: &str) -> Result<Agent> {
        let result = self.call_ok(&["agent", "get", name])?;
        Ok(parse::<AgentJson>(&result["agent"], "agent get")?.into())
    }

    fn tabs_in(&self, workspace_id: &str) -> Result<Vec<Tab>> {
        #[derive(Deserialize)]
        struct TabJson {
            tab_id: String,
            label: String,
        }
        let result = self.call_ok(&["tab", "list", "--workspace", workspace_id])?;
        let list: Vec<TabJson> = parse(&result["tabs"], "tab list")?;
        Ok(list
            .into_iter()
            .map(|t| Tab {
                id: t.tab_id,
                label: t.label,
            })
            .collect())
    }

    fn panes_in(&self, workspace_id: &str) -> Result<Vec<Pane>> {
        let result = self.call_ok(&["pane", "list", "--workspace", workspace_id])?;
        let list: Vec<PaneJson> = parse(&result["panes"], "pane list")?;
        Ok(list.into_iter().map(Pane::from).collect())
    }

    fn pane(&self, pane_id: &str) -> Result<Pane> {
        let result = self.call_pane(&["pane", "get", pane_id])?;
        Ok(parse::<PaneJson>(&result["pane"], "pane get")?.into())
    }

    fn visible_tab(&self) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct WorkspaceJson {
            focused: bool,
            active_tab_id: Option<String>,
        }
        let result = self.call_ok(&["workspace", "list"])?;
        let list: Vec<WorkspaceJson> = parse(&result["workspaces"], "workspace list")?;
        Ok(list
            .into_iter()
            .find(|w| w.focused)
            .and_then(|w| w.active_tab_id))
    }

    fn at_shell_prompt(&self, pane_id: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct ProcessInfo {
            shell_pid: Option<u32>,
            foreground_process_group_id: Option<u32>,
            #[serde(default)]
            foreground_processes: Vec<Process>,
        }
        #[derive(Deserialize)]
        struct Process {
            pid: u32,
        }
        let result = self.call_ok(&["pane", "process-info", "--pane", pane_id])?;
        let info: ProcessInfo = parse(&result["process_info"], "pane process-info")?;
        let shell_alone = info.shell_pid.is_some()
            && info.shell_pid == info.foreground_process_group_id
            && info
                .foreground_processes
                .iter()
                .all(|p| Some(p.pid) == info.shell_pid);
        // A shell still running its rc files is in the foreground too; only the
        // drawn prompt says it's done, and `agent start` refuses it until then.
        Ok(shell_alone && !self.visible_text(pane_id)?.trim().is_empty())
    }

    fn shell_pid(&self, pane_id: &str) -> Result<Option<u32>> {
        let result = self.call_pane(&["pane", "process-info", "--pane", pane_id])?;
        Ok(result["process_info"]["shell_pid"]
            .as_u64()
            .and_then(|p| p.try_into().ok()))
    }

    fn pane_pids_within(&self, pane_id: &str, timeout: Duration) -> Result<Option<PanePids>> {
        #[derive(Deserialize)]
        struct ProcessInfo {
            shell_pid: Option<u32>,
            #[serde(default)]
            foreground_processes: Vec<Process>,
        }
        #[derive(Deserialize)]
        struct Process {
            pid: u32,
        }
        let args = ["pane", "process-info", "--pane", pane_id];
        let Some(out) = crate::shell::run_within(&mut self.command(&args), timeout)
            .context("run herdr pane process-info")?
        else {
            return Ok(None);
        };
        let result = pane_reply(&args, reply(&args, out)?)?;
        let info: ProcessInfo = parse(&result["process_info"], "pane process-info")?;
        Ok(Some(PanePids {
            shell: info.shell_pid,
            foreground: info.foreground_processes.iter().map(|p| p.pid).collect(),
        }))
    }

    fn foreground_processes(&self, pane_id: &str) -> Result<Vec<ForegroundProcess>> {
        #[derive(Deserialize)]
        struct ProcessInfo {
            #[serde(default)]
            foreground_processes: Vec<ForegroundProcess>,
        }
        let result = self.call_pane(&["pane", "process-info", "--pane", pane_id])?;
        let info: ProcessInfo = parse(&result["process_info"], "pane process-info")?;
        Ok(info.foreground_processes)
    }

    // `pane read` prints plain text, not a JSON envelope.
    fn visible_text(&self, pane_id: &str) -> Result<String> {
        let args = [
            "pane", "read", pane_id, "--source", "visible", "--format", "text",
        ];
        let out = self
            .command(&args)
            .output()
            .with_context(|| format!("run herdr {}", private_names::command(&args, 2)))?;
        if !out.status.success() {
            bail!(
                "herdr pane read failed: {}",
                private_names::output(&out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    // `agent read` prints plain text, or a JSON error envelope when it fails.
    fn recent_text(&self, pane_id: &str, lines: usize) -> Result<String> {
        let lines = lines.to_string();
        let args = [
            "agent",
            "read",
            pane_id,
            "--source",
            "recent-unwrapped",
            "--lines",
            &lines,
            "--format",
            "text",
        ];
        let out = self
            .command(&args)
            .output()
            .with_context(|| format!("run herdr {}", private_names::command(&args, 2)))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        match serde_json::from_slice::<ErrorEnvelope>(&out.stdout)
            .or_else(|_| serde_json::from_slice::<ErrorEnvelope>(&out.stderr))
        {
            Ok(env) => bail!(
                "herdr agent read: {} ({})",
                private_names::quoted(&env.error.message),
                env.error.code
            ),
            Err(_) => bail!(
                "herdr agent read failed: {}",
                private_names::output(&out.stderr)
            ),
        }
    }

    fn create_tab(
        &self,
        workspace_id: &str,
        cwd: &Path,
        label: &str,
        env: &[(&str, &str)],
    ) -> Result<NewTab> {
        let cwd = cwd.to_str().context("cwd is not UTF-8")?;
        let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut argv = vec![
            "tab",
            "create",
            "--workspace",
            workspace_id,
            "--cwd",
            cwd,
            "--label",
            label,
            "--no-focus",
        ];
        for pair in &env {
            argv.extend(["--env", pair]);
        }
        let result = self.call_ok(&argv)?;
        Ok(NewTab {
            tab_id: parse(&result["tab"]["tab_id"], "tab create")?,
            pane_id: parse(&result["root_pane"]["pane_id"], "tab create")?,
        })
    }

    fn close_tab(&self, tab_id: &str) -> Result<()> {
        self.call_ok(&["tab", "close", tab_id]).map(drop)
    }

    fn split(
        &self,
        pane_id: &str,
        side: Side,
        share: f64,
        cwd: &Path,
        env: &[(&str, &str)],
    ) -> Result<String> {
        let ratio = target_ratio(side, share)?;
        let cwd = cwd.to_str().context("cwd is not UTF-8")?;
        let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut argv = vec![
            "pane",
            "split",
            pane_id,
            "--direction",
            side.direction(),
            "--ratio",
            &ratio,
            "--cwd",
            cwd,
            "--no-focus",
        ];
        for pair in &env {
            argv.extend(["--env", pair]);
        }
        let result = self.call_ok(&argv)?;
        let new: String = parse(&result["pane"]["pane_id"], "pane split")?;
        if side.swaps()
            && let Err(e) = self.swap(pane_id, &new, false)
        {
            let _ = self.close_pane(&new);
            return Err(e);
        }
        Ok(new)
    }

    fn close_pane(&self, pane_id: &str) -> Result<()> {
        self.call_ok(&["pane", "close", pane_id]).map(drop)
    }

    fn move_pane(&self, pane_id: &str, to: MoveTo) -> Result<Moved> {
        let result = match to {
            MoveTo::NewTab => {
                self.call_ok(&["pane", "move", pane_id, "--new-tab", "--no-focus"])?
            }
            MoveTo::Beside {
                target,
                tab,
                side,
                share,
            } => {
                let ratio = target_ratio(side, share)?;
                self.call_ok(&[
                    "pane",
                    "move",
                    pane_id,
                    "--tab",
                    tab,
                    "--target-pane",
                    target,
                    "--split",
                    side.direction(),
                    "--ratio",
                    &ratio,
                    "--no-focus",
                ])?
            }
        };
        let moved = &result["move_result"];
        Ok(match moved["changed"].as_bool() {
            Some(true) => Moved::Changed,
            _ => Moved::Unchanged(moved["reason"].as_str().unwrap_or("no reason given").into()),
        })
    }

    fn swap_into(&self, pane_id: &str, target: &str) -> Result<()> {
        self.swap(target, pane_id, false)
    }

    fn start_claude(
        &self,
        name: &str,
        pane_id: &str,
        timeout: Duration,
        args: &[String],
    ) -> Result<StartOutcome> {
        let timeout = millis(timeout.min(MAX_START_TIMEOUT));
        let mut argv = vec![
            "agent",
            "start",
            name,
            "--kind",
            "claude",
            "--pane",
            pane_id,
            "--timeout",
            &timeout,
        ];
        if !args.is_empty() {
            argv.push("--");
            argv.extend(args.iter().map(String::as_str));
        }
        match self.call(&argv)? {
            Ok(result) => Ok(StartOutcome::Ready(
                parse::<AgentJson>(&result["agent"], "agent start")?.into(),
            )),
            Err(e) if e.code == "agent_not_ready" => Ok(StartOutcome::Blocked),
            Err(e) => bail!(
                "herdr agent start: {} ({})",
                private_names::quoted(&e.message),
                e.code
            ),
        }
    }

    fn wait(&self, name: &str, until: &[AgentStatus], timeout: Duration) -> Result<WaitOutcome> {
        let timeout = millis(timeout);
        let mut argv = vec!["agent", "wait", name, "--timeout", &timeout];
        for status in until {
            argv.extend(["--until", status.as_str()]);
        }
        match self.call(&argv)? {
            Ok(_) => Ok(WaitOutcome::Reached),
            Err(e) if e.code == "timeout" => Ok(WaitOutcome::TimedOut),
            Err(e) => bail!(
                "herdr agent wait: {} ({})",
                private_names::quoted(&e.message),
                e.code
            ),
        }
    }

    fn prompt(&self, name: &str, text: &str) -> Result<()> {
        let args = ["agent", "prompt", name, text];
        match self.call(&args)? {
            Err(e) if e.code == "agent_not_ready" => Err(anyhow::Error::new(AgentNotReady)
                .context(format!(
                    "herdr agent prompt: {}",
                    private_names::quoted(&e.message)
                ))),
            Err(e) if e.code == "agent_blocked" => Err(anyhow::Error::new(AgentBlocked).context(
                format!("herdr agent prompt: {}", private_names::quoted(&e.message)),
            )),
            reply => ok_reply(&args, reply).map(drop),
        }
    }

    fn submit(&self, name: &str) -> Result<()> {
        self.call_ok(&["agent", "send-keys", name, "enter"])
            .map(drop)
    }

    fn focus(&self, pane_id: &str) -> Result<()> {
        self.call_ok(&["agent", "focus", pane_id]).map(drop)
    }

    fn focused_pane(&self) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct FocusJson {
            pane_id: String,
            #[serde(default)]
            focused: bool,
        }
        let result = self.call_ok(&["pane", "list"])?;
        let list: Vec<FocusJson> = parse(&result["panes"], "pane list")?;
        Ok(list.into_iter().find(|p| p.focused).map(|p| p.pane_id))
    }

    fn focus_plugin_pane(&self, pane_id: &str) -> Result<()> {
        self.call_ok(&["plugin", "pane", "focus", pane_id])
            .map(drop)
    }

    fn rename_agent(&self, pane_id: &str, name: &str) -> Result<Renamed> {
        match self.call(&["agent", "rename", pane_id, name])? {
            Ok(_) => Ok(Renamed::Done),
            Err(e) if e.code == "agent_name_taken" => Ok(Renamed::Taken(
                private_names::quoted(&e.message).into_owned(),
            )),
            Err(e) if e.code == "agent_launch_pending" => Ok(Renamed::LaunchPending),
            Err(e) => bail!(
                "herdr agent rename: {} ({})",
                private_names::quoted(&e.message),
                e.code
            ),
        }
    }

    // herdr 0.9.5 reads `--source` as an unknown option unless the pane comes
    // first, and prints nothing on success.
    fn label_pane(&self, pane_id: &str, label: Option<&str>) -> Result<()> {
        let mut argv = vec!["pane", "report-metadata", pane_id, "--source", "loopherd"];
        match label {
            Some(label) => argv.extend(["--agent", "claude", "--display-agent", label]),
            None => argv.push("--clear-display-agent"),
        }
        let out = self
            .command(&argv)
            .output()
            .with_context(|| format!("run herdr {}", private_names::command(&argv, 2)))?;
        if out.status.success() {
            return Ok(());
        }
        match serde_json::from_slice::<ErrorEnvelope>(&out.stdout)
            .or_else(|_| serde_json::from_slice::<ErrorEnvelope>(&out.stderr))
        {
            Ok(env) => bail!(
                "herdr pane report-metadata: {} ({})",
                private_names::quoted(&env.error.message),
                env.error.code
            ),
            Err(_) => bail!(
                "herdr pane report-metadata failed: {}",
                private_names::output(&out.stderr)
            ),
        }
    }

    fn open_plugin_pane(
        &self,
        entrypoint: &str,
        placement: &Placement,
        env: &[(&str, &str)],
    ) -> Result<Landed> {
        let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut argv = vec![
            "plugin",
            "pane",
            "open",
            "--plugin",
            "loopherd",
            "--entrypoint",
            entrypoint,
        ];
        let mut resize = None;
        if let Placement::Split {
            pane,
            side,
            share,
            focus,
        } = placement
        {
            resize = Some(split_resize(*side, *share)?);
            argv.extend([
                "--placement",
                "split",
                "--target-pane",
                pane,
                "--direction",
                side.direction(),
                if *focus { "--focus" } else { "--no-focus" },
            ]);
        }
        for pair in &env {
            argv.extend(["--env", pair]);
        }
        let out = self
            .command(&argv)
            .output()
            .with_context(|| format!("run herdr {}", argv[..3].join(" ")))?;
        if !out.status.success() {
            match [&out.stdout, &out.stderr]
                .into_iter()
                .find_map(|bytes| serde_json::from_slice::<ErrorEnvelope>(bytes).ok())
            {
                Some(env) => bail!(
                    "herdr plugin pane open: {} ({})",
                    private_names::quoted(&env.error.message),
                    env.error.code
                ),
                None => bail!(
                    "herdr plugin pane open failed: {}",
                    private_names::output(&out.stderr)
                ),
            }
        }
        let (
            Placement::Split {
                pane, side, focus, ..
            },
            Some((toward_new, amount)),
        ) = (placement, resize)
        else {
            return Ok(Landed::AsPlaced);
        };
        let mut landed = Landed::AsPlaced;
        let mut toward_new = toward_new;
        if side.swaps() {
            let opened = serde_json::from_slice::<Value>(&out.stdout)
                .context("herdr plugin pane open: a reply that isn't JSON")
                .and_then(|reply| {
                    parse::<String>(
                        &reply["result"]["plugin_pane"]["pane"]["pane_id"],
                        "plugin pane open",
                    )
                });
            // Unnamed, the pane can't be closed, so a fallback would open a second view.
            match opened {
                Ok(new) => {
                    if let Err(e) = self.swap(pane, &new, *focus) {
                        let _ = self.close_pane(&new);
                        return Err(e);
                    }
                }
                Err(e) => {
                    landed = Landed::Unswapped(format!("{e:#}"));
                    toward_new = side.direction();
                }
            }
        }
        // Resizing the target, not the new pane, moves the divider between them.
        let amount = amount.to_string();
        let args = [
            "pane",
            "resize",
            "--pane",
            pane,
            "--direction",
            toward_new,
            "--amount",
            &amount,
        ];
        if let Err(e) = self.call_ok(&args) {
            eprintln!("loopherd: the plugin pane opened at half the split: {e:#}");
        }
        Ok(landed)
    }

    fn plugin(&self, id: &str, timeout: Duration) -> Result<Option<Plugin>> {
        let args = ["plugin", "list", "--plugin", id, "--json"];
        let listed = self.call_ok_within(&args, timeout)?;
        let plugins: Vec<PluginJson> = parse(&listed["plugins"], &args.join(" "))?;
        Ok(plugins
            .into_iter()
            .find(|p| p.plugin_id == id)
            .map(|p| Plugin {
                enabled: p.enabled,
                version: p.version,
                linked: (p.source.kind == "local").then_some(p.plugin_root),
                repo: (p.source.owner.zip(p.source.repo))
                    .map(|(owner, repo)| format!("{owner}/{repo}")),
                pinned: p.source.requested_ref,
            }))
    }

    fn live_session(&self, session: &str) -> String {
        match crate::install_hook::claude_dir() {
            Ok(dir) => crate::continuation::live_session(&dir, session),
            Err(_) => session.to_string(),
        }
    }

    fn unasked_socket(&self) -> Option<PathBuf> {
        unasked_socket(|name| std::env::var_os(name))
    }

    fn socket(&self) -> Option<PathBuf> {
        socket_from_env().or_else(
            || match self.command(&["status", "server", "--json"]).output() {
                Ok(out) if out.status.success() => {
                    let status: Value = serde_json::from_slice(&out.stdout).ok()?;
                    status["socket"].as_str().map(PathBuf::from)
                }
                _ => self.unasked_socket(),
            },
        )
    }

    fn server(&self, timeout: Duration) -> Result<Server> {
        let mut probe = self.command(&["status", "server", "--json"]);
        let out = match crate::shell::run_within(&mut probe, timeout) {
            Err(e)
                if e.downcast_ref::<std::io::Error>().map(std::io::Error::kind)
                    == Some(std::io::ErrorKind::NotFound) =>
            {
                return Ok(Server::Missing);
            }
            Err(e) => return Err(e.context("run herdr status server --json")),
            Ok(None) => {
                return Ok(Server::NoAnswer {
                    socket: self.unasked_socket(),
                });
            }
            Ok(Some(out)) => out,
        };
        if !out.status.success() {
            bail!(
                "herdr status server --json failed: {}",
                private_names::output(&out.stderr)
            );
        }
        let status: Value = serde_json::from_slice(&out.stdout)
            .with_context(|| MalformedReply("status server --json".into()))?;
        let socket = status["socket"]
            .as_str()
            .map(PathBuf::from)
            .or_else(socket_from_env);
        Ok(match status["running"].as_bool() {
            Some(true) => Server::Running {
                socket,
                version: status["version"].as_str().map(str::to_string),
            },
            _ => Server::NotRunning { socket },
        })
    }
}

/// The socket when herdr can't be asked. Only Windows, where herdr names no
/// socket in a pane's environment, guesses one: on Unix a guessed default could
/// match a record's socket and pass for a herdr that may well be running.
fn unasked_socket(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    match cfg!(windows) {
        true => herdr_socket(var),
        false => var("HERDR_SOCKET_PATH")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
    }
}

/// The socket herdr itself would pick:
/// `$HERDR_SOCKET_PATH`, then `$HERDR_SESSION`'s, then the default, under
/// `$XDG_CONFIG_HOME`, else `%APPDATA%` on Windows and `~/.config` elsewhere.
/// On Windows the path names a marker file, which says nothing about whether
/// the server is up: only connecting does.
fn herdr_socket(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| var(name).filter(|v| !v.is_empty());
    if let Some(socket) = var("HERDR_SOCKET_PATH") {
        return Some(socket.into());
    }
    let config = match var("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(windows) => PathBuf::from(var("APPDATA")?),
        None => PathBuf::from(var("HOME")?).join(".config"),
    }
    .join("herdr");
    Some(match var("HERDR_SESSION") {
        Some(session) => config.join("sessions").join(session).join("herdr.sock"),
        None => config.join("herdr.sock"),
    })
}

/// `$HERDR_SOCKET_PATH`, which herdr sets in its panes.
pub fn socket_from_env() -> Option<PathBuf> {
    std::env::var_os("HERDR_SOCKET_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake::FakeHerdr;

    fn socket_with(vars: &[(&str, &str)]) -> Option<PathBuf> {
        herdr_socket(|name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn herdr_socket_is_found_in_herdrs_order() {
        let home = if cfg!(windows) { "APPDATA" } else { "HOME" };
        let config = if cfg!(windows) {
            PathBuf::from("/home/me/AppData/Roaming/herdr")
        } else {
            PathBuf::from("/home/me/.config/herdr")
        };
        let root = if cfg!(windows) {
            "/home/me/AppData/Roaming"
        } else {
            "/home/me"
        };
        let all = [
            ("HERDR_SOCKET_PATH", "/run/env.sock"),
            ("HERDR_SESSION", "dev"),
            (home, root),
        ];
        assert_eq!(socket_with(&all), Some("/run/env.sock".into()));
        assert_eq!(
            socket_with(&all[1..]),
            Some(config.join("sessions").join("dev").join("herdr.sock"))
        );
        assert_eq!(
            socket_with(&[("HERDR_SOCKET_PATH", ""), (home, root)]),
            Some(config.join("herdr.sock"))
        );
        assert_eq!(
            socket_with(&[("XDG_CONFIG_HOME", "/xdg"), (home, root)]),
            Some(PathBuf::from("/xdg/herdr/herdr.sock"))
        );
        assert_eq!(socket_with(&[]), None);
    }

    #[test]
    fn an_unasked_herdr_s_socket_is_guessed_only_on_windows() {
        let home = if cfg!(windows) { "APPDATA" } else { "HOME" };
        let unasked = |vars: &[(&str, &str)]| {
            unasked_socket(|name| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| OsString::from(v))
            })
        };
        let session = [("HERDR_SESSION", "dev"), (home, "/home/me")];
        let guessed = socket_with(&session);
        assert!(guessed.is_some());
        match cfg!(windows) {
            true => assert_eq!(unasked(&session), guessed),
            false => assert_eq!(unasked(&session), None),
        }
        assert_eq!(unasked(&[(home, "/home/me")]).is_some(), cfg!(windows));
        assert_eq!(
            unasked(&[("HERDR_SOCKET_PATH", "/run/env.sock"), (home, "/home/me")]),
            Some(PathBuf::from("/run/env.sock"))
        );
    }

    const UNASKED_HOME: &str = "LOOPHERD_TEST_UNASKED_HOME";

    #[test]
    fn cli_herdr_with_no_herdr_to_ask_guesses_a_socket_only_on_windows() {
        let home = tempfile::tempdir().unwrap();
        let no_herdr = home.path().join("bin");
        std::fs::create_dir(&no_herdr).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "herdr::tests::print_cli_herdrs_socket_in_child",
            ])
            .env(UNASKED_HOME, home.path())
            .env("PATH", &no_herdr)
            .env("HOME", home.path())
            .env("APPDATA", home.path())
            .env_remove("HERDR_BIN_PATH")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_SESSION")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let socket = String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("socket=").map(str::to_string));
        let guessed = home.path().join("herdr").join("herdr.sock");
        let expected = match cfg!(windows) {
            true => format!("{:?}", Some(guessed)),
            false => "None".to_string(),
        };
        assert_eq!(socket.as_deref(), Some(expected.as_str()), "{out:?}");
    }

    const SLOW_HERDR: &str = "LOOPHERD_TEST_SLOW_HERDR";

    #[cfg(unix)]
    #[test]
    fn cli_herdr_whose_server_doesnt_answer_guesses_no_socket_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let herdr = bin.join("herdr");
        std::fs::write(&herdr, "#!/bin/sh\nexec sleep 10\n").unwrap();
        std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "herdr::tests::print_cli_herdrs_server_in_child",
            ])
            .env(SLOW_HERDR, "1")
            .env("PATH", format!("{}:/bin:/usr/bin", bin.display()))
            .env("HOME", home.path())
            .env("HERDR_SESSION", "dev")
            .env_remove("HERDR_BIN_PATH")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let server = String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("server=").map(str::to_string));
        let unasked = format!("{:?}", Server::NoAnswer { socket: None });
        assert_eq!(server.as_deref(), Some(unasked.as_str()), "{out:?}");
    }

    #[test]
    fn print_cli_herdrs_server_in_child() {
        if std::env::var_os(SLOW_HERDR).is_some() {
            let server = CliHerdr.server(Duration::from_millis(200)).unwrap();
            println!("server={server:?}");
        }
    }

    const PANE_PIDS_HERDR: &str = "LOOPHERD_TEST_PANE_PIDS_HERDR";

    #[cfg(unix)]
    #[test]
    fn cli_herdr_reads_a_panes_pids_within_a_time_limit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let herdr = dir.path().join("herdr");
        std::fs::write(
            &herdr,
            r#"#!/bin/sh
case "$4" in
w1:p1) printf '{"result":{"process_info":{"shell_pid":20,"foreground_processes":[{"pid":30},{"pid":31}]}}}' ;;
w1:p2) printf '{"error":{"code":"pane_not_found","message":"pane w1:p2 not found"}}' >&2; exit 1 ;;
*) exec sleep 30 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "herdr::tests::print_cli_herdrs_pane_pids_in_child",
            ])
            .env(PANE_PIDS_HERDR, "1")
            .env("PATH", format!("{}:/bin:/usr/bin", dir.path().display()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(20), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<_> = stdout.lines().filter(|l| l.starts_with("pids: ")).collect();
        assert_eq!(
            lines,
            [
                "pids: Some(PanePids { shell: Some(20), foreground: [30, 31] })",
                "pids: PaneNotFound=true",
                "pids: None",
            ],
            "{out:?}"
        );
    }

    #[test]
    fn print_cli_herdrs_pane_pids_in_child() {
        if std::env::var_os(PANE_PIDS_HERDR).is_none() {
            return;
        }
        let pids = |pane, secs| CliHerdr.pane_pids_within(pane, Duration::from_secs(secs));
        println!("pids: {:?}", pids("w1:p1", 10).unwrap());
        let error = pids("w1:p2", 10).unwrap_err();
        println!("pids: PaneNotFound={}", error.is::<events::PaneNotFound>());
        println!("pids: {:?}", pids("w1:p3", 1).unwrap());
    }

    const REFUSING_HERDR: &str = "LOOPHERD_TEST_REFUSING_HERDR";

    #[cfg(unix)]
    #[test]
    fn cli_herdr_maps_herdrs_refusals_of_an_unstarted_pane_and_a_booting_agent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let herdr = dir.path().join("herdr");
        std::fs::write(
            &herdr,
            r#"#!/bin/sh
case "$1 $2" in
"pane process-info") code=pane_not_found; message="pane w1:p1 not found" ;;
"agent prompt") code=agent_not_ready; message="agent lead-h is not running" ;;
*) code=unexpected; message="$*" ;;
esac
printf '{"error":{"code":"%s","message":"%s"}}' "$code" "$message" >&2
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "herdr::tests::print_cli_herdrs_refusals_in_child",
            ])
            .env(REFUSING_HERDR, "1")
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with("refused:"))
            .collect();
        assert_eq!(
            lines,
            [
                "refused: shell_pid PaneNotFound: herdr pane process-info: \
                 pane w1:p1 not found: herdr has no such pane running",
                "refused: prompt AgentNotReady: herdr agent prompt: \
                 agent lead-h is not running: the agent isn't running in its pane yet",
            ],
            "{out:?}"
        );
    }

    const QUOTING_HERDR: &str = "LOOPHERD_TEST_QUOTING_HERDR";

    /// herdr's words for a call by its first two, as an answer on a machine
    /// with a private herd `machine` and its member `name` shows them.
    #[cfg(unix)]
    #[test]
    fn an_answer_cuts_a_private_name_from_every_herdr_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let herdr = dir.path().join("herdr");
        std::fs::write(
            &herdr,
            r#"#!/bin/sh
code=unexpected
case "$1 $2 $4" in
"agent prompt ready") code=agent_not_ready ;;
"agent prompt blocked") code=agent_blocked ;;
"agent rename taken") code=agent_name_taken ;;
"agent list "*) printf '{"result":{"agents":[{"name":"x","pane_id":7,"tab_id":"machine"}]}}'; exit 0 ;;
"agent focus "*) [ "$3" = json ] || { printf 'no pane machine' >&2; exit 1; } ;;
"pane read "* | "status server "*) printf 'no pane machine' >&2; exit 1 ;;
"agent read "* | "pane report-metadata "*) [ "$3" = json ] || { printf 'no pane machine' >&2; exit 1; } ;;
"plugin pane "*) [ "$7" = json ] || { printf 'no pane machine' >&2; exit 1; } ;;
"pane process-info "*) code=pane_not_found ;;
"pane get "*) printf 'not json'; exit 0 ;;
esac
printf '{"error":{"code":"%s","message":"pane w1:p1 runs name in /srv/machine"}}' "$code" >&2
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "herdr::tests::print_cli_herdrs_quotes_in_child",
            ])
            .env(QUOTING_HERDR, dir.path())
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<_> = stdout.lines().filter(|l| l.starts_with("said: ")).collect();
        let quote = "pane w1:p1 runs [private] in /srv/[private]";
        assert_eq!(
            lines,
            [
                &format!("said: herdr agent start: {quote} (unexpected)"),
                &format!("said: herdr agent wait: {quote} (unexpected)"),
                &format!("said: herdr agent rename: {quote} (unexpected)"),
                &format!("said: taken: {quote}"),
                &format!("said: {AgentNotReady}: herdr agent prompt: {quote}"),
                &format!("said: {AgentBlocked}: herdr agent prompt: {quote}"),
                "said: herdr agent focus failed: no pane [private]",
                &format!("said: herdr agent focus: {quote} (unexpected)"),
                &format!("said: herdr pane process-info: {quote}"),
                "said: parse herdr pane get output",
                "said: parse herdr agent list output",
                "said: herdr pane read failed: no pane [private]",
                &format!("said: herdr agent read: {quote} (unexpected)"),
                "said: herdr agent read failed: no pane [private]",
                &format!("said: herdr pane report-metadata: {quote} (unexpected)"),
                "said: herdr pane report-metadata failed: no pane [private]",
                &format!("said: herdr plugin pane open: {quote} (unexpected)"),
                "said: herdr plugin pane open failed: no pane [private]",
                "said: herdr status server --json failed: no pane [private]",
                "said: run herdr agent focus",
                "said: run herdr plugin list",
                "said: run herdr pane read",
                "said: run herdr agent read",
                "said: run herdr pane report-metadata",
            ],
            "{out:?}"
        );
    }

    #[test]
    fn print_cli_herdrs_quotes_in_child() {
        let Some(root) = std::env::var_os(QUOTING_HERDR) else {
            return;
        };
        let answer = private_names::tests::answer(Path::new(&root), "machine", "name", "");
        let second = Duration::from_secs(1);
        private_names::answering(&answer, || {
            let args = ["--add-dir".to_string(), "/srv/machine".to_string()];
            let start = CliHerdr.start_claude("pr-9", "w1:p1", second, &args);
            println!("said: {:#}", start.map(drop).unwrap_err());
            let wait = CliHerdr.wait("pr-9", &[AgentStatus::Idle], second);
            println!("said: {:#}", wait.map(drop).unwrap_err());
            let rename = |to| CliHerdr.rename_agent("w1:p1", to);
            println!("said: {:#}", rename("pr-9").map(drop).unwrap_err());
            match rename("taken").unwrap() {
                Renamed::Taken(why) => println!("said: taken: {why}"),
                _ => println!("said: not taken"),
            }
            for text in ["ready", "blocked"] {
                let error = CliHerdr.prompt("pr-9", text).unwrap_err();
                let whys: Vec<String> = error.chain().map(ToString::to_string).collect();
                println!("said: {}: {}", whys[1], whys[0]);
            }
            println!("said: {:#}", CliHerdr.focus("/srv/machine").unwrap_err());
            let said = |error: anyhow::Error| println!("said: {error}");
            said(CliHerdr.focus("json").unwrap_err());
            said(CliHerdr.shell_pid("w1:p1").map(drop).unwrap_err());
            said(CliHerdr.pane("w1:p1").map(drop).unwrap_err());
            println!("said: {:#}", CliHerdr.agents().map(drop).unwrap_err());
            said(CliHerdr.visible_text("w1:p1").unwrap_err());
            for pane in ["json", "w1:p1"] {
                said(CliHerdr.recent_text(pane, 1).unwrap_err());
            }
            for pane in ["json", "w1:p1"] {
                said(CliHerdr.label_pane(pane, None).unwrap_err());
            }
            for entrypoint in ["json", "view"] {
                let opened = CliHerdr.open_plugin_pane(entrypoint, &Placement::Manifest, &[]);
                said(opened.map(drop).unwrap_err());
            }
            said(
                CliHerdr
                    .server(Duration::from_secs(10))
                    .map(drop)
                    .unwrap_err(),
            );
            std::fs::remove_file(Path::new(&root).join("herdr")).unwrap();
            said(CliHerdr.focus("machine").unwrap_err());
            said(CliHerdr.plugin("machine", second).map(drop).unwrap_err());
            said(CliHerdr.visible_text("machine").unwrap_err());
            said(CliHerdr.recent_text("machine", 1).unwrap_err());
            said(CliHerdr.label_pane("machine", None).unwrap_err());
        });
    }

    #[test]
    fn print_cli_herdrs_refusals_in_child() {
        if std::env::var_os(REFUSING_HERDR).is_none() {
            return;
        }
        let kind = |error: &anyhow::Error| match () {
            () if error.is::<events::PaneNotFound>() => "PaneNotFound",
            () if error.is::<AgentNotReady>() => "AgentNotReady",
            () => "unmapped",
        };
        let error = CliHerdr.shell_pid("w1:p1").unwrap_err();
        println!("refused: shell_pid {}: {error:#}", kind(&error));
        let error = CliHerdr.prompt("lead-h", "hi").unwrap_err();
        println!("refused: prompt {}: {error:#}", kind(&error));
    }

    const PANE_HERDR: &str = "LOOPHERD_TEST_PANE_HERDR";

    /// Each route from a pane to its live herdr, led to a stand-in that records
    /// its calls. `tests/herdr_hidden.rs` holds the same for the other binaries.
    #[cfg(unix)]
    #[test]
    fn a_test_binary_started_in_a_pane_never_reaches_its_herdr() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls = dir.path().join("calls");
        let herdr = bin.join("herdr");
        let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", calls.display());
        std::fs::write(&herdr, script).unwrap();
        std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Fixed, not inherited: were the hook broken, that would find the live herdr.
        let bare = OsString::from("/usr/bin:/bin");
        let with_herdr =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&bare))).unwrap();
        let probe = |bin_path: &std::ffi::OsStr, path: &std::ffi::OsStr, hidden: bool| {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "--nocapture",
                    "herdr::tests::call_herdr_in_child",
                ])
                .env(PANE_HERDR, "1")
                .env("HERDR_BIN_PATH", bin_path)
                .env("PATH", path)
                .env("HERDR_SOCKET_PATH", dir.path().join("live.sock"))
                .env("HOME", dir.path())
                .env_remove(crate::no_herdr::HIDDEN);
            if hidden {
                child.env(crate::no_herdr::HIDDEN, "1");
            }
            let out = child.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        for (bin_path, path) in [
            (herdr.as_os_str(), &bare),
            ("".as_ref(), &with_herdr),
            (herdr.as_os_str(), &with_herdr),
        ] {
            // Unhidden, the same child does reach it, so the check below can fail.
            probe(bin_path, path, true);
            assert!(calls.exists(), "the stand-in was never in reach");
            std::fs::remove_file(&calls).unwrap();

            let said = probe(bin_path, path, false);
            let called = std::fs::read_to_string(&calls).unwrap_or_default();
            assert_eq!(called, "", "{said}");
            assert!(said.contains("socket=None"), "{said}");
            let dirs = said.lines().filter_map(|l| l.strip_prefix("on PATH: "));
            crate::no_herdr::remove_links(dirs);
        }
    }

    #[test]
    fn call_herdr_in_child() {
        if std::env::var_os(PANE_HERDR).is_some() {
            println!("called={:?}", CliHerdr.call(&["agent", "list"]));
            println!("socket={:?}", socket_from_env());
            let path = std::env::var_os("PATH").unwrap();
            for dir in std::env::split_paths(&path) {
                println!("on PATH: {}", dir.display());
            }
        }
    }

    #[test]
    fn print_cli_herdrs_socket_in_child() {
        if std::env::var_os(UNASKED_HOME).is_some() {
            println!("socket={:?}", CliHerdr.socket());
        }
    }

    #[test]
    fn a_split_shrinks_the_new_pane_from_half_by_growing_its_target_toward_it() {
        for (side, toward_new) in [
            (Side::Right, "right"),
            (Side::Left, "left"),
            (Side::Above, "up"),
            (Side::Below, "down"),
        ] {
            let (direction, amount) = split_resize(side, 0.4).unwrap();
            assert_eq!(direction, toward_new);
            assert!((amount - 0.1).abs() < 1e-9, "{side:?}: {amount}");
        }
        assert_eq!(split_resize(Side::Above, 0.5).unwrap(), ("up", 0.0));
    }

    #[test]
    fn a_pane_left_of_or_above_its_target_gets_the_ratio_the_swap_hands_it() {
        assert_eq!(target_ratio(Side::Left, 0.6).unwrap(), "0.6");
        assert_eq!(target_ratio(Side::Above, 0.6).unwrap(), "0.6");
        assert_eq!(target_ratio(Side::Right, 0.25).unwrap(), "0.75");
        assert_eq!(target_ratio(Side::Below, 0.25).unwrap(), "0.75");
    }

    #[test]
    fn a_split_wider_than_half_is_refused_and_opens_nothing() {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let pane = herdr.add_tab("w1", "t", Path::new("/src"), true);
        let wide = Placement::Split {
            pane,
            side: Side::Above,
            share: 0.6,
            focus: false,
        };

        let err = herdr.open_plugin_pane("view", &wide, &[]).unwrap_err();

        assert!(format!("{err:#}").contains("at most half"), "{err:#}");
        assert!(herdr.plugin_panes().is_empty());
    }

    fn two_tabs() -> (FakeHerdr, String, String) {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let pane = herdr.add_tab("w1", "a", Path::new("/src"), true);
        let target = herdr.add_tab("w1", "b", Path::new("/src"), true);
        (herdr, pane, target)
    }

    #[test]
    fn a_dock_with_a_bad_share_fails_before_the_pane_leaves_its_tab() {
        let (herdr, pane, target) = two_tabs();
        let tab = herdr.pane(&pane).unwrap().tab_id;

        let failed = dock(&herdr, &pane, &target, Side::Below, 1.5).unwrap_err();

        assert_eq!(failed.at, DockStep::MoveOut);
        assert!(format!("{:#}", failed.error).contains("between 0 and 1"));
        assert_eq!(herdr.pane(&pane).unwrap().tab_id, tab);
    }

    #[test]
    fn a_dock_beside_a_missing_target_fails_before_the_pane_leaves_its_tab() {
        let (herdr, pane, _) = two_tabs();
        let tab = herdr.pane(&pane).unwrap().tab_id;

        let failed = dock(&herdr, &pane, "w1:gone", Side::Below, 0.4).unwrap_err();

        assert_eq!(failed.at, DockStep::MoveOut);
        assert_eq!(herdr.pane(&pane).unwrap().tab_id, tab);
    }

    #[test]
    fn a_dock_moves_the_pane_back_into_the_tab_its_first_lookup_found() {
        let (mut herdr, pane, target) = two_tabs();
        let tab = herdr.pane(&target).unwrap().tab_id;
        herdr.fail_pane_get_after_move = true;

        dock(&herdr, &pane, &target, Side::Below, 0.4).unwrap();

        herdr.fail_pane_get_after_move = false;
        assert_eq!(herdr.docks()[0].tab, tab);
        assert_eq!(herdr.pane(&pane).unwrap().tab_id, tab);
    }

    /// A tab holding `a`, `b` and `c` in layout order, each running an agent.
    fn three_panes() -> (FakeHerdr, [String; 3]) {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let a = herdr.add_tab("w1", "a", Path::new("/src"), true);
        let tab = herdr.pane(&a).unwrap().tab_id;
        let b = herdr.split(&tab, Path::new("/src"));
        let c = herdr.split(&tab, Path::new("/src"));
        let herdr = [&a, &b, &c]
            .iter()
            .fold(herdr, |h, p| h.with_live_agent(None, None, p));
        (herdr, [a, b, c])
    }

    #[test]
    fn closing_the_focused_pane_returns_focus_to_the_pane_focused_before_it() {
        let (herdr, [a, _, c]) = three_panes();
        herdr.focus(&c).unwrap();
        herdr.focus(&a).unwrap();

        herdr.close_pane(&a).unwrap();

        assert_eq!(herdr.focused_pane().unwrap(), Some(c));
    }

    #[test]
    fn closing_a_pane_focused_from_the_tab_s_root_returns_focus_to_the_root() {
        let (herdr, [a, _, c]) = three_panes();
        herdr.focus(&c).unwrap();

        herdr.close_pane(&c).unwrap();

        assert_eq!(herdr.focused_pane().unwrap(), Some(a));
    }

    #[test]
    fn closing_the_root_with_no_focus_before_it_focuses_the_next_in_layout_order() {
        let (herdr, [a, b, _]) = three_panes();
        herdr.focus(&a).unwrap();

        herdr.close_pane(&a).unwrap();

        assert_eq!(herdr.focused_pane().unwrap(), Some(b));
    }

    #[test]
    fn closing_the_last_pane_of_a_tab_focuses_the_previous_tab_s_focused_pane() {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        herdr.add_tab("w1", "a", Path::new("/src"), true);
        let b = herdr.add_tab("w1", "b", Path::new("/src"), true);
        let tab_b = herdr.pane(&b).unwrap().tab_id;
        let b2 = herdr.split(&tab_b, Path::new("/src"));
        let c = herdr.add_tab("w1", "c", Path::new("/src"), true);
        let herdr = herdr
            .with_live_agent(None, None, &b2)
            .with_live_agent(None, None, &c);
        herdr.focus(&b2).unwrap();
        herdr.focus(&c).unwrap();

        herdr.close_pane(&c).unwrap();

        assert_eq!(herdr.focused_pane().unwrap(), Some(b2));
    }

    #[test]
    fn closing_the_last_pane_of_the_first_tab_focuses_the_next_tab() {
        let (herdr, pane, target) = two_tabs();
        let herdr = herdr.with_live_agent(None, None, &pane);
        herdr.focus(&pane).unwrap();

        herdr.close_pane(&pane).unwrap();

        assert_eq!(herdr.focused_pane().unwrap(), Some(target));
    }

    #[test]
    fn closing_the_last_pane_of_a_tab_closes_the_tab() {
        let (herdr, pane, _) = two_tabs();
        let tab = herdr.pane(&pane).unwrap().tab_id;

        herdr.close_pane(&pane).unwrap();

        assert!(herdr.tabs().iter().all(|t| t.id != tab));
    }

    #[test]
    fn a_swap_fails_while_the_server_is_down() {
        let (herdr, pane, target) = two_tabs();
        herdr.set_unreachable(true);

        let err = herdr.swap_into(&pane, &target).unwrap_err();

        assert!(format!("{err:#}").contains("not running"), "{err:#}");
        assert_eq!(herdr.mutations(), 0);
    }
}
