//! In-memory herdr for tests.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};

use super::events::{Connection, OnPush, PaneNotFound, Pushed, Subscriber, Subscription};
use super::{
    Agent, AgentStatus, ForegroundProcess, Herdr, Landed, MalformedReply, MoveTo, Moved, NewTab,
    Pane, PanePids, Placement, Plugin, Server, Side, StartOutcome, Tab, WaitOutcome, Workspace,
};
use super::{AgentBlocked, AgentNotReady};

/// How a Claude agent started by the fake behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Startup {
    Ready,
    /// Ready, then Claude exits and its agent is gone.
    ReadyThenExits,
    /// Blocked at startup, then idle once waited on.
    BlockedThenIdle,
    /// Blocked at startup, then Claude exits, as when the human picks a
    /// dialog's exit option, and its agent is gone.
    BlockedThenExits,
    BlockedForever,
    /// Never becomes ready and isn't blocked.
    Hangs,
    Fails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeTab {
    pub id: String,
    pub workspace_id: String,
    pub cwd: PathBuf,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FakePane {
    id: String,
    tab_id: String,
    workspace_id: String,
    cwd: PathBuf,
    at_prompt: bool,
    /// `at_shell_prompt` polls left before the shell reaches its prompt; `None` is never.
    polls_until_prompt: Option<u32>,
    shell_pid: Option<u32>,
    label: Option<String>,
}

impl FakePane {
    fn to_pane(&self) -> Pane {
        Pane {
            id: self.id.clone(),
            tab_id: self.tab_id.clone(),
            workspace_id: self.workspace_id.clone(),
            cwd: Some(self.cwd.clone()),
            label: self.label.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    pub from: String,
    pub pane: String,
    pub side: Side,
    /// The new pane's share of the split, in thousandths.
    pub share: u32,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
}

/// A pane moved beside another by [`Herdr::move_pane`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dock {
    pub pane: String,
    pub target: String,
    /// The tab named for the move, as `target`'s.
    pub tab: String,
    pub side: Side,
    /// The moved pane's share of the split, in thousandths.
    pub share: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub name: String,
    pub pane_id: String,
    pub args: Vec<String>,
}

#[derive(Default)]
struct State {
    /// Set by [`FakeHerdr::set_unreachable`], for a herdr going down mid-test.
    down: bool,
    /// Set by [`FakeHerdr::set_malformed`].
    malformed: bool,
    next_id: u32,
    shell_pid_reads: u32,
    close_after_reads: u32,
    tabs: Vec<FakeTab>,
    panes: Vec<FakePane>,
    agents: Vec<Agent>,
    started: Vec<Started>,
    prompts: Vec<(String, String)>,
    focused: Vec<String>,
    /// The pane herdr has focused: the last one focused, unless a move
    /// took it out of its tab, when herdr focuses a pane left there, or it
    /// closed (`State::focus_after_closing`).
    focus: Option<String>,
    /// The pane each tab started focused on, its first, by tab.
    roots: Vec<(String, String)>,
    splits: Vec<Split>,
    /// The env each [`Herdr::create_tab`] gave its tab's shell, by root pane.
    tab_envs: Vec<(String, Vec<(String, String)>)>,
    docks: Vec<Dock>,
    moves: u32,
    plugin_panes: Vec<PluginPane>,
    /// Panes the split plugin panes opened into.
    plugin_pane_ids: Vec<String>,
    visible_tab: Option<String>,
    refuse_popup: bool,
    /// Sidebar labels by pane.
    labels: Vec<(String, String)>,
    /// What `pane process-info` reports by pane, in place of its default.
    foregrounds: Vec<(String, ForegroundProcess)>,
    /// The foreground's pids by pane; a pane without any has only its shell's.
    foreground_pids: Vec<(String, Vec<u32>)>,
    /// A pane, the reads of its pids left before its foreground changes, and to what.
    next_foreground_pids: Option<(String, u32, Vec<u32>)>,
    label_calls: u32,
    /// Panes whose pending agent `agent list` shows by the name its start gave it.
    starting: Vec<String>,
    /// Every `agent rename`, as pane and name.
    renames: Vec<(String, String)>,
    /// Visible text by pane; a pane without one reads as empty.
    screens: Vec<(String, String)>,
    /// Replaces a pane's screen when its agent is next prompted.
    screen_on_prompt: Option<(String, String)>,
    /// A prompted agent stays as it was, rather than going `working` as
    /// Claude does on any prompt but a slash command.
    idle_on_prompt: bool,
    /// An agent that takes a prompt and would go `working` reads `done`
    /// instead, as when it finishes before a wait sees it working.
    done_on_prompt: bool,
    /// A prompted agent reads `done` whether or not it takes the prompt, as
    /// when its own turn ends as the paste lands.
    turn_ends_on_prompt: bool,
    /// Submissions (a prompt's own Enter, or a later one) left to swallow,
    /// leaving the text in the input box and the agent idle.
    enters_to_swallow: u32,
    /// Enters pressed with [`Herdr::submit`], by agent.
    submits: Vec<String>,
    /// Text left unsubmitted in an agent's input box, by agent.
    typed: Vec<(String, String)>,
    agent_polls: u32,
    /// How many more `agents()` calls fail before herdr answers again.
    agents_failures: u32,
    /// `agent` calls left that answer without the session.
    sessionless_gets: u32,
    /// `agent` fails, as when herdr stops answering after a start.
    agent_unreadable: bool,
    /// `agent` calls left that fail.
    failed_gets: u32,
    mutations: u32,
    calls: u32,
    /// Panes restored with an agent herdr hasn't resumed yet.
    resume_pending: Vec<Resume>,
}

/// A pane herdr restored to resume its agent once a client attaches.
struct Resume {
    pane: String,
    /// Reads answered `pane_not_found` before herdr starts the pane; `None`, never.
    reads: Option<u32>,
    /// Prompts refused as `agent_not_ready` once started, while Claude boots in its shell.
    booting: u32,
    /// Prompts refused so far because Claude was still booting.
    refused: u32,
}

impl State {
    /// Whether this `agent` call fails, counting it.
    fn agent_get_fails(&mut self) -> bool {
        let fails = self.agent_unreadable || self.failed_gets > 0;
        self.failed_gets = self.failed_gets.saturating_sub(1);
        fails
    }

    /// Fails as herdr does reading a pane it hasn't started, counting the read.
    fn read_runtime(&mut self, pane_id: &str) -> Result<()> {
        let Some(resume) = self.resume_pending.iter_mut().find(|r| r.pane == pane_id) else {
            return Ok(());
        };
        match &mut resume.reads {
            Some(0) => Ok(()),
            left => {
                if let Some(n) = left {
                    *n -= 1;
                }
                Err(anyhow::Error::new(PaneNotFound).context(format!("pane {pane_id} not found")))
            }
        }
    }

    /// Refuses a prompt as herdr does until the resumed Claude in `pane_id` runs.
    fn prompt_runtime(&mut self, pane_id: &str) -> Result<()> {
        let Some(resume) = self.resume_pending.iter_mut().find(|r| r.pane == pane_id) else {
            return Ok(());
        };
        if resume.reads != Some(0) {
            bail!("agent target {pane_id} not found (agent_not_found)");
        }
        if resume.booting > 0 {
            resume.booting -= 1;
            resume.refused += 1;
            return Err(anyhow::Error::new(AgentNotReady).context(format!(
                "agent {pane_id} is no longer the pane foreground process"
            )));
        }
        Ok(())
    }

    fn panes_in_tab<'a>(&'a self, tab_id: &'a str) -> impl Iterator<Item = &'a FakePane> {
        self.panes.iter().filter(move |p| p.tab_id == tab_id)
    }

    /// The panes focused in `tab_id`, oldest first, starting from the root
    /// a tab opens focused on.
    fn focus_history<'a>(&'a self, tab_id: &'a str) -> impl DoubleEndedIterator<Item = &'a str> {
        let in_tab = move |id: &&String| self.panes_in_tab(tab_id).any(|p| &p.id == *id);
        let root = self.roots.iter().find(|(t, _)| t == tab_id).map(|(_, p)| p);
        let root = root.filter(in_tab);
        root.into_iter()
            .chain(self.focused.iter().filter(in_tab))
            .map(String::as_str)
    }

    /// The pane focused last in `tab_id`, else its first.
    fn tab_focus(&self, tab_id: &str) -> Option<String> {
        let first = || self.panes_in_tab(tab_id).next().map(|p| p.id.as_str());
        self.focus_history(tab_id)
            .next_back()
            .or_else(first)
            .map(str::to_string)
    }

    /// Where herdr 0.9.5 moves focus when the focused `closed` pane closes:
    /// within its tab, to the pane focused before it (a tab opens focused on
    /// its root), else the next in layout order, else the one before; from a
    /// tab's last pane, to the previous tab's focus, or the next tab's from
    /// the first. herdr closes a
    /// workspace its last pane leaves; the fake keeps it, focusing nothing.
    /// herdr remembers one earlier focus per tab where the fake searches all.
    fn focus_after_closing(&self, closed: &FakePane) -> Option<String> {
        let tab: Vec<&str> = self
            .panes_in_tab(&closed.tab_id)
            .map(|p| p.id.as_str())
            .collect();
        if tab.len() > 1 {
            let before = self
                .focus_history(&closed.tab_id)
                .rev()
                .find(|id| *id != closed.id);
            let pos = tab.iter().position(|id| *id == closed.id)?;
            let ordered = tab.get(pos + 1).unwrap_or(&tab[pos.saturating_sub(1)]);
            return Some(before.unwrap_or(ordered).to_string());
        }
        let tabs: Vec<&str> = self
            .tabs
            .iter()
            .filter(|t| t.workspace_id == closed.workspace_id)
            .map(|t| t.id.as_str())
            .collect();
        let pos = tabs.iter().position(|id| *id == closed.tab_id)?;
        let neighbor = match pos {
            0 => tabs.get(1)?,
            _ => tabs[pos - 1],
        };
        self.tab_focus(neighbor)
    }
}

/// An opened plugin pane's entrypoint, placement and env, sorted by key.
pub type PluginPane = (String, Placement, Vec<(String, String)>);

/// Claude's prompt box holding `typed`, collapsed to a placeholder as Claude
/// shows a paste over 800 characters or three lines.
fn input_box(typed: &str) -> String {
    let rule = "─".repeat(40);
    let lines = typed.lines().count();
    let shown = if typed.chars().count() > 800 || lines > 3 {
        format!("[Pasted text #1 +{} lines]", lines.saturating_sub(1))
    } else {
        typed.to_string()
    };
    format!("{rule}\n❯ {shown}\n{rule}\n").replace("❯ \n", "❯\n")
}

pub const FAKE_SOCKET: &str = "/run/fake/herdr.sock";

pub type OnPrompt = Box<dyn Fn(&str) + Send + Sync>;

pub struct FakeHerdr {
    pub workspaces: Vec<Workspace>,
    pub startup: Startup,
    pub fail_create_tab: bool,
    pub fail_close_tab: bool,
    pub fail_prompt: bool,
    /// `prompt` delivers its text, then fails, as a remote failure can.
    pub fail_prompt_after_delivery: bool,
    /// A delivered prompt's first tool call opens a dialog, leaving the agent blocked.
    pub prompt_opens_dialog: bool,
    /// A dialog opens just before `prompt`, which herdr then refuses.
    pub dialog_before_prompt: bool,
    /// Claude exits as `prompt` arrives, which fails with its agent gone.
    pub exit_on_prompt: bool,
    pub fail_focus: bool,
    /// `focus` fails for this one pane.
    pub fail_focus_of: Option<String>,
    /// herdr leaves the `n`th pane move (from 1) where it was, for `reason`.
    pub unmoved: Option<(u32, String)>,
    /// herdr leaves every swap unmade, so a pane bound left of or above its
    /// target fails: a new one opens nowhere, a docked one only reaches the tab.
    pub fail_swap: bool,
    /// herdr's reply names no plugin pane, so one left of or above its
    /// target lands unswapped.
    pub unnamed_plugin_panes: bool,
    pub fail_wait: bool,
    /// A dialog opens just after a `wait` sees its status, leaving the agent blocked.
    pub dialog_after_wait: bool,
    /// Every `agent` call fails, as a timeout does.
    pub fail_agent_get: bool,
    pub fail_visible_text: bool,
    pub fail_shell_pid: bool,
    /// `pane_pids_within` runs out of time, as with a wedged server.
    pub hang_pane_pids: bool,
    /// `shell_pid` fails for this one pane after answering it this many times.
    pub fail_shell_pid_of: Option<(String, u32)>,
    /// This one pane closes once `shell_pid` has answered it this many times,
    /// and reads of it then answer `pane_not_found`.
    pub close_after_shell_pid_reads: Option<(String, u32)>,
    /// After `start_claude`, this many `agent` calls answer without the
    /// session, as herdr does before it has read it; a ready start's reply too.
    pub session_after_gets: u32,
    /// A ready start's reply lacks the session, which the next `agent` call gives.
    pub ready_without_session: bool,
    /// After `start_claude`, every `agent` call fails.
    pub agent_get_fails_after_start: bool,
    /// After `start_claude`, this many `agent` calls fail before herdr answers again.
    pub failed_gets_after_start: u32,
    /// A tab from `create_tab` reaches its shell prompt after this many
    /// `at_shell_prompt` polls; `None` is never.
    pub new_tab_prompt_after: Option<u32>,
    /// Agents added with [`FakeHerdr::with_resuming_agent`] stay launch-pending,
    /// unnamed and sessionless for this many `agents()` calls; `None` is forever.
    pub resume_settles_after: Option<u32>,
    /// Every call fails, as when no herdr server is running.
    pub unreachable: bool,
    /// `pane get` fails without saying the pane is missing, as a timeout does.
    pub fail_pane_get: bool,
    /// `pane list` fails, as a timeout does.
    pub fail_panes_in: bool,
    /// `pane process-info` leaves out each process's argv, as herdr does
    /// for one in state D, Z or X.
    pub omit_argv: bool,
    /// `pane process-info` fails for this one pane without saying it's missing, as a timeout does.
    pub fail_process_info_of: Option<String>,
    /// `pane get` fails as [`Self::fail_pane_get`] does once any pane has moved.
    pub fail_pane_get_after_move: bool,
    /// `agents()` fails as herdr answering in a shape loopherd can't parse.
    pub malformed_agents: bool,
    /// `agents()` blocks until a value arrives or the sender drops, like a hung herdr.
    pub agents_gate: Option<Mutex<Receiver<()>>>,
    /// Runs inside every `agents()` call, before it answers.
    pub on_agents: Option<Box<dyn Fn() + Send + Sync>>,
    /// Runs inside every `agent` call with its target, before it answers.
    pub on_agent_get: Option<OnPrompt>,
    /// Runs inside every `start_claude` call, before it starts anything.
    pub on_start: Option<Box<dyn Fn() + Send + Sync>>,
    /// Runs inside every `prompt` call with its text, before it sends anything.
    pub on_prompt: Option<OnPrompt>,
    pub socket: Option<PathBuf>,
    pub version: String,
    /// Answers `server` in place of a running server at `version`.
    pub server: Option<Server>,
    /// `server` fails, as when `herdr status server` exits nonzero.
    pub fail_server: bool,
    /// The loopherd plugin; installed, enabled and at the crate's version by default.
    pub loopherd_plugin: Option<Plugin>,
    /// Sessions Claude continued, each to the one it continued in.
    pub continued: BTreeMap<String, String>,
    state: Mutex<State>,
}

impl FakeHerdr {
    pub fn new(workspaces: &[(&str, &str)]) -> Self {
        FakeHerdr {
            workspaces: workspaces
                .iter()
                .map(|(id, label)| Workspace {
                    id: id.to_string(),
                    label: label.to_string(),
                })
                .collect(),
            startup: Startup::Ready,
            fail_create_tab: false,
            fail_close_tab: false,
            fail_prompt: false,
            fail_prompt_after_delivery: false,
            prompt_opens_dialog: false,
            dialog_before_prompt: false,
            exit_on_prompt: false,
            fail_focus: false,
            fail_focus_of: None,
            unmoved: None,
            fail_swap: false,
            fail_panes_in: false,
            omit_argv: false,
            fail_process_info_of: None,
            unnamed_plugin_panes: false,
            fail_wait: false,
            dialog_after_wait: false,
            fail_agent_get: false,
            fail_visible_text: false,
            fail_shell_pid: false,
            hang_pane_pids: false,
            fail_shell_pid_of: None,
            close_after_shell_pid_reads: None,
            session_after_gets: 0,
            ready_without_session: false,
            agent_get_fails_after_start: false,
            failed_gets_after_start: 0,
            new_tab_prompt_after: Some(0),
            resume_settles_after: Some(0),
            unreachable: false,
            fail_pane_get: false,
            fail_pane_get_after_move: false,
            malformed_agents: false,
            agents_gate: None,
            on_agents: None,
            on_agent_get: None,
            on_start: None,
            on_prompt: None,
            socket: Some(FAKE_SOCKET.into()),
            version: "0.9.5".into(),
            server: None,
            fail_server: false,
            loopherd_plugin: Some(Plugin {
                enabled: true,
                version: env!("CARGO_PKG_VERSION").into(),
                linked: None,
                repo: Some("junderdo/loopherd".into()),
                pinned: None,
            }),
            continued: BTreeMap::new(),
            state: Mutex::default(),
        }
    }

    pub fn set_idle_on_prompt(&self) {
        self.state.lock().unwrap().idle_on_prompt = true;
    }

    pub fn set_done_on_prompt(&self) {
        self.state.lock().unwrap().done_on_prompt = true;
    }

    pub fn set_turn_ends_on_prompt(&self) {
        self.state.lock().unwrap().turn_ends_on_prompt = true;
    }

    /// The next `count` submissions leave the text unsubmitted in the agent's
    /// input box, as Claude does with an Enter that arrives too early.
    pub fn swallow_enters(&self, count: u32) {
        self.state.lock().unwrap().enters_to_swallow = count;
    }

    pub fn submits(&self) -> Vec<String> {
        self.state.lock().unwrap().submits.clone()
    }

    /// Submits `text` in `name`'s input box, or leaves it there showing
    /// while Enters are being swallowed.
    fn enter(&self, name: &str, text: &str) -> Result<()> {
        let pane = self.find(name)?.pane_id;
        let mut state = self.state.lock().unwrap();
        if state.enters_to_swallow > 0 {
            state.enters_to_swallow -= 1;
            state.typed.push((name.to_string(), text.to_string()));
            drop(state);
            self.set_screen(&pane, &input_box(text));
            return Ok(());
        }
        let working = !state.idle_on_prompt && !text.starts_with('/');
        let taken = match state.done_on_prompt {
            true => AgentStatus::Done,
            false => AgentStatus::Working,
        };
        let was_typed = state
            .screens
            .iter()
            .any(|(p, s)| p == &pane && s == &input_box(text));
        drop(state);
        if was_typed {
            self.set_screen(&pane, &input_box(""));
        }
        if working {
            self.set_status(name, taken);
        }
        Ok(())
    }

    /// Adds a live agent that already exists in the session.
    pub fn with_agent(self, name: &str) -> Self {
        self.with_live_agent(Some(name), None, "w9:p9")
    }

    /// Adds a live agent whose pane's directory is `cwd`.
    pub fn with_agent_at(self, name: &str, pane_id: &str, cwd: &Path) -> Self {
        self.push_agent(Some(name), None, pane_id, false);
        self.state.lock().unwrap().agents.last_mut().unwrap().cwd = Some(cwd.to_path_buf());
        self
    }

    pub fn with_agent_in(self, name: &str, status: AgentStatus) -> Self {
        self.push_agent(Some(name), None, "w9:p9", false);
        self.state.lock().unwrap().agents.last_mut().unwrap().status = status;
        self
    }

    pub fn with_live_agent(self, name: Option<&str>, session: Option<&str>, pane_id: &str) -> Self {
        self.push_agent(name, session, pane_id, false);
        self
    }

    /// Claude continued session `from` in `to`.
    pub fn with_continuation(mut self, from: &str, to: &str) -> Self {
        self.continued.insert(from.into(), to.into());
        self
    }

    pub fn with_raw_agent(self, agent: Agent) -> Self {
        self.state.lock().unwrap().agents.push(agent);
        self
    }

    /// Calls that create, close, start or prompt anything.
    pub fn mutations(&self) -> u32 {
        self.state.lock().unwrap().mutations
    }

    /// Every call to herdr, reads included.
    pub fn calls(&self) -> u32 {
        self.state.lock().unwrap().calls
    }

    fn called(&self) {
        self.state.lock().unwrap().calls += 1;
    }

    fn mutating(&self) {
        self.state.lock().unwrap().mutations += 1;
    }

    /// An agent herdr is still resuming after a restart.
    pub fn with_resuming_agent(self, name: &str, session: &str, pane_id: &str) -> Self {
        self.push_agent(Some(name), Some(session), pane_id, true);
        self
    }

    /// Adds a tab with one pane, as a restart restores it. Returns the pane ID.
    pub fn add_tab(&self, workspace_id: &str, label: &str, cwd: &Path, at_prompt: bool) -> String {
        let tab = self.new_tab(workspace_id, cwd, label);
        self.state
            .lock()
            .unwrap()
            .panes
            .iter_mut()
            .find(|p| p.id == tab.pane_id)
            .unwrap()
            .at_prompt = at_prompt;
        tab.pane_id
    }

    /// Splits a new shell pane into `tab_id`. Returns the pane ID.
    pub fn split(&self, tab_id: &str, cwd: &Path) -> String {
        let mut state = self.state.lock().unwrap();
        state.next_id += 1;
        let workspace_id = tab_id.split_once(':').expect("fake tab id").0.to_string();
        let id = format!("{workspace_id}:p{}", state.next_id);
        state.panes.push(FakePane {
            id: id.clone(),
            tab_id: tab_id.to_string(),
            workspace_id,
            cwd: cwd.to_path_buf(),
            at_prompt: true,
            polls_until_prompt: Some(0),
            shell_pid: None,
            label: None,
        });
        id
    }

    pub fn tabs(&self) -> Vec<FakeTab> {
        self.state.lock().unwrap().tabs.clone()
    }

    pub fn started(&self) -> Vec<Started> {
        self.state.lock().unwrap().started.clone()
    }

    pub fn prompts(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().prompts.clone()
    }

    /// Panes passed to `focus` or `focus_plugin_pane`, in order.
    /// Focusing isn't a mutation.
    pub fn focused(&self) -> Vec<String> {
        self.state.lock().unwrap().focused.clone()
    }

    pub fn has_pane(&self, pane_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .panes
            .iter()
            .any(|p| p.id == pane_id)
    }

    fn refuse_swap(&self, side: Side) -> Result<()> {
        if self.fail_swap && side.swaps() {
            bail!("herdr pane swap left them in place (not_found)");
        }
        Ok(())
    }

    /// The env [`Herdr::create_tab`] gave the shell of the tab rooted at `pane_id`.
    pub fn tab_env(&self, pane_id: &str) -> Vec<(String, String)> {
        let state = self.state.lock().unwrap();
        let found = state.tab_envs.iter().find(|(pane, _)| pane == pane_id);
        found.map(|(_, env)| env.clone()).unwrap_or_default()
    }

    pub fn splits(&self) -> Vec<Split> {
        self.state.lock().unwrap().splits.clone()
    }

    pub fn docks(&self) -> Vec<Dock> {
        self.state.lock().unwrap().docks.clone()
    }

    /// The plugin panes opened as the manifest places them: entrypoint and env.
    pub fn popups(&self) -> Vec<(String, Vec<(String, String)>)> {
        self.plugin_panes()
            .into_iter()
            .filter(|(_, placement, _)| *placement == Placement::Manifest)
            .map(|(entrypoint, _, env)| (entrypoint, env))
            .collect()
    }

    /// The panes split plugin panes opened into, in order.
    pub fn plugin_pane_ids(&self) -> Vec<String> {
        self.state.lock().unwrap().plugin_pane_ids.clone()
    }

    /// Names `pane_id` as `pane rename` does.
    pub fn set_label(&self, pane_id: &str, label: &str) {
        let mut state = self.state.lock().unwrap();
        let pane = state.panes.iter_mut().find(|p| p.id == pane_id);
        pane.expect("fake pane").label = Some(label.to_string());
    }

    /// `pane process-info` reports `name` running `argv` in `pane_id`.
    pub fn set_foreground(&self, pane_id: &str, name: &str, argv: &[&str]) {
        let process = ForegroundProcess {
            name: name.into(),
            argv: argv.iter().map(|a| a.to_string()).collect(),
        };
        let mut state = self.state.lock().unwrap();
        state.foregrounds.retain(|(p, _)| p != pane_id);
        state.foregrounds.push((pane_id.into(), process));
    }

    pub fn set_foreground_pids(&self, pane_id: &str, pids: &[u32]) {
        let mut state = self.state.lock().unwrap();
        state.foreground_pids.retain(|(p, _)| p != pane_id);
        state.foreground_pids.push((pane_id.into(), pids.to_vec()));
    }

    /// `pane_id`'s foreground becomes `pids` after `reads` more reads of it, as
    /// when a Claude starts in its shell.
    pub fn set_foreground_pids_after(&self, pane_id: &str, reads: u32, pids: &[u32]) {
        let mut state = self.state.lock().unwrap();
        state.next_foreground_pids = Some((pane_id.into(), reads, pids.to_vec()));
    }

    /// The human's client shows `pane_id`'s tab.
    pub fn show_tab_of(&self, pane_id: &str) {
        let mut state = self.state.lock().unwrap();
        let tab = state
            .panes
            .iter()
            .find(|p| p.id == pane_id)
            .unwrap()
            .tab_id
            .clone();
        state.visible_tab = Some(tab);
    }

    pub fn plugin_panes(&self) -> Vec<PluginPane> {
        self.state.lock().unwrap().plugin_panes.clone()
    }

    /// The next plugin panes are refused, as herdr does while another modal is open.
    pub fn refuse_popups(&self) {
        self.state.lock().unwrap().refuse_popup = true;
    }

    /// The label `label_pane` last left on `pane_id`. Labelling isn't a mutation.
    pub fn label(&self, pane_id: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let found = state.labels.iter().find(|(p, _)| p == pane_id);
        found.map(|(_, label)| label.clone())
    }

    pub fn label_calls(&self) -> u32 {
        self.state.lock().unwrap().label_calls
    }

    fn push_agent(&self, name: Option<&str>, session: Option<&str>, pane_id: &str, pending: bool) {
        let (ws, n) = pane_id.split_once(":p").expect("fake pane id");
        self.state.lock().unwrap().agents.push(Agent {
            name: name.map(str::to_string),
            pane_id: pane_id.into(),
            tab_id: format!("{ws}:t{n}"),
            status: AgentStatus::Idle,
            session_id: session.map(str::to_string),
            launch_pending: pending,
            cwd: None,
            title: None,
            display_agent: None,
        });
    }

    fn new_tab(&self, workspace_id: &str, cwd: &Path, label: &str) -> NewTab {
        let mut state = self.state.lock().unwrap();
        state.next_id += 1;
        let n = state.next_id;
        let tab = NewTab {
            tab_id: format!("{workspace_id}:t{n}"),
            pane_id: format!("{workspace_id}:p{n}"),
        };
        state.roots.push((tab.tab_id.clone(), tab.pane_id.clone()));
        state.tabs.push(FakeTab {
            id: tab.tab_id.clone(),
            workspace_id: workspace_id.to_string(),
            cwd: cwd.to_path_buf(),
            label: label.to_string(),
        });
        state.panes.push(FakePane {
            id: tab.pane_id.clone(),
            tab_id: tab.tab_id.clone(),
            workspace_id: workspace_id.to_string(),
            cwd: cwd.to_path_buf(),
            at_prompt: true,
            polls_until_prompt: Some(0),
            shell_pid: None,
            label: None,
        });
        tab
    }

    pub fn set_shell_pid(&self, pane_id: &str, pid: Option<u32>) {
        let mut state = self.state.lock().unwrap();
        let pane = state.panes.iter_mut().find(|p| p.id == pane_id);
        pane.expect("fake pane").shell_pid = pid;
    }

    /// herdr restored `pane_id` with an agent it resumes only once a client
    /// attaches: reads of the pane fail `reads` times first, or always, then
    /// `booting` prompts are refused while Claude starts in its shell.
    pub fn resume_pending(&self, pane_id: &str, reads: Option<u32>, booting: u32) {
        let mut state = self.state.lock().unwrap();
        state.resume_pending.push(Resume {
            pane: pane_id.to_string(),
            reads,
            booting,
            refused: 0,
        });
    }

    /// Prompts refused while Claude booted in each [`FakeHerdr::resume_pending`]
    /// pane, in the order those were added.
    pub fn boot_refusals(&self) -> Vec<u32> {
        let state = self.state.lock().unwrap();
        state.resume_pending.iter().map(|r| r.refused).collect()
    }

    pub fn set_screen(&self, pane_id: &str, text: &str) {
        let mut state = self.state.lock().unwrap();
        state.screens.retain(|(p, _)| p != pane_id);
        state.screens.push((pane_id.to_string(), text.to_string()));
    }

    /// The pane shows `text` once its agent is next prompted, as a dialog
    /// that a prompt opens does.
    pub fn set_screen_on_prompt(&self, pane_id: &str, text: &str) {
        self.state.lock().unwrap().screen_on_prompt = Some((pane_id.to_string(), text.to_string()));
    }

    /// The agent's pane closes outside loopherd.
    pub fn remove_agent(&self, name: &str) {
        self.state
            .lock()
            .unwrap()
            .agents
            .retain(|a| a.name.as_deref() != Some(name));
    }

    pub fn fail_next_agents(&self, calls: u32) {
        self.state.lock().unwrap().agents_failures = calls;
    }

    pub fn set_unreachable(&self, down: bool) {
        self.state.lock().unwrap().down = down;
    }

    pub fn set_malformed(&self, malformed: bool) {
        self.state.lock().unwrap().malformed = malformed;
    }

    /// Adds `name` in `pane_id` as `agent start` leaves it: pending, shown
    /// by its name, until [`FakeHerdr::settle`] or `resume_settles_after`.
    pub fn with_starting_agent(self, name: &str, pane_id: &str) -> Self {
        self.push_agent(Some(name), None, pane_id, true);
        self.state.lock().unwrap().starting.push(pane_id.into());
        self
    }

    /// Every `agent rename`, as pane and name.
    pub fn renames(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().renames.clone()
    }

    /// Puts `name` back in `pane_id` as a restart's resume does, pending
    /// until [`FakeHerdr::settle`] or `resume_settles_after`.
    pub fn resume_agent(&self, name: &str, session: &str, pane_id: &str) {
        self.push_agent(Some(name), Some(session), pane_id, true);
    }

    pub fn settle(&self) {
        self.state
            .lock()
            .unwrap()
            .agents
            .iter_mut()
            .for_each(|a| a.launch_pending = false);
    }

    fn is_down(&self) -> bool {
        self.unreachable || self.state.lock().unwrap().down
    }

    /// herdr takes an agent's name or its pane's ID as a target.
    fn find(&self, name: &str) -> Result<Agent> {
        self.state
            .lock()
            .unwrap()
            .agents
            .iter()
            .find(|a| a.name.as_deref() == Some(name) || a.pane_id == name)
            .cloned()
            .ok_or_else(|| anyhow!("agent {name} not found"))
    }

    pub fn set_status(&self, name: &str, status: AgentStatus) {
        let mut state = self.state.lock().unwrap();
        if let Some(a) = state
            .agents
            .iter_mut()
            .find(|a| a.name.as_deref() == Some(name))
        {
            a.status = status;
            if status == AgentStatus::Idle && a.session_id.is_none() {
                a.session_id = Some(format!("session-{name}"));
            }
        }
    }
}

impl FakeHerdr {
    /// `agents` once its gate, if any, has opened.
    fn agents_now(&self) -> Result<Vec<Agent>> {
        if let Some(on_agents) = &self.on_agents {
            on_agents();
        }
        if self.is_down() {
            bail!("herdr server not running");
        }
        if self.malformed_agents || self.state.lock().unwrap().malformed {
            return Err(anyhow!("expected an array").context(MalformedReply("agent list".into())));
        }
        let mut state = self.state.lock().unwrap();
        if state.agents_failures > 0 {
            state.agents_failures -= 1;
            bail!("herdr agent list timed out");
        }
        state.agent_polls += 1;
        let settled = self
            .resume_settles_after
            .is_some_and(|n| state.agent_polls > n);
        if settled {
            state
                .agents
                .iter_mut()
                .for_each(|a| a.launch_pending = false);
        }
        let starting = state.starting.clone();
        Ok(state
            .agents
            .iter()
            .map(
                |a| match a.launch_pending && !starting.contains(&a.pane_id) {
                    true => Agent {
                        name: None,
                        session_id: None,
                        ..a.clone()
                    },
                    false => a.clone(),
                },
            )
            .collect())
    }
}

impl Herdr for FakeHerdr {
    fn live_session(&self, session: &str) -> String {
        let mut live = session;
        for _ in 0..self.continued.len() {
            match self.continued.get(live) {
                Some(next) => live = next,
                None => break,
            }
        }
        live.to_string()
    }

    fn workspaces(&self) -> Result<Vec<Workspace>> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        Ok(self.workspaces.clone())
    }

    fn agents_within(&self, timeout: Duration) -> Result<Option<Vec<Agent>>> {
        self.called();
        if let Some(gate) = &self.agents_gate {
            let opened = gate.lock().unwrap().recv_timeout(timeout);
            if opened == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                return Ok(None);
            }
        }
        self.agents_now().map(Some)
    }

    fn agents(&self) -> Result<Vec<Agent>> {
        self.called();
        if let Some(gate) = &self.agents_gate {
            let _ = gate.lock().unwrap().recv();
        }
        self.agents_now()
    }

    fn agent(&self, name: &str) -> Result<Agent> {
        self.called();
        if let Some(on_agent_get) = &self.on_agent_get {
            on_agent_get(name);
        }
        if self.fail_agent_get || self.state.lock().unwrap().agent_get_fails() {
            bail!("herdr agent get {name} failed");
        }
        let mut agent = self.find(name)?;
        let mut state = self.state.lock().unwrap();
        if state.sessionless_gets > 0 {
            state.sessionless_gets -= 1;
            agent.session_id = None;
        }
        Ok(agent)
    }

    fn tabs_in(&self, workspace_id: &str) -> Result<Vec<Tab>> {
        self.called();
        Ok(self
            .state
            .lock()
            .unwrap()
            .tabs
            .iter()
            .filter(|t| t.workspace_id == workspace_id)
            .map(|t| Tab {
                id: t.id.clone(),
                label: t.label.clone(),
            })
            .collect())
    }

    fn panes_in(&self, workspace_id: &str) -> Result<Vec<Pane>> {
        self.called();
        if self.fail_panes_in {
            bail!("herdr pane list timed out");
        }
        Ok(self
            .state
            .lock()
            .unwrap()
            .panes
            .iter()
            .filter(|p| p.workspace_id == workspace_id)
            .map(FakePane::to_pane)
            .collect())
    }

    fn pane(&self, pane_id: &str) -> Result<Pane> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let state = self.state.lock().unwrap();
        if self.fail_pane_get || (self.fail_pane_get_after_move && state.moves > 0) {
            bail!("herdr pane get timed out");
        }
        let pane = state.panes.iter().find(|p| p.id == pane_id);
        Ok(pane
            .ok_or_else(|| {
                anyhow::Error::new(PaneNotFound).context(format!("pane {pane_id} not found"))
            })?
            .to_pane())
    }

    fn visible_tab(&self) -> Result<Option<String>> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        Ok(self.state.lock().unwrap().visible_tab.clone())
    }

    fn at_shell_prompt(&self, pane_id: &str) -> Result<bool> {
        self.called();
        let mut state = self.state.lock().unwrap();
        let pane = state
            .panes
            .iter_mut()
            .find(|p| p.id == pane_id)
            .ok_or_else(|| anyhow!("pane {pane_id} not found"))?;
        match &mut pane.polls_until_prompt {
            Some(0) => {}
            Some(n) => *n -= 1,
            None => return Ok(false),
        }
        Ok(pane.at_prompt && pane.polls_until_prompt == Some(0))
    }

    /// A split plugin pane runs the plugin's command; any other pane only its shell.
    fn foreground_processes(&self, pane_id: &str) -> Result<Vec<ForegroundProcess>> {
        self.called();
        let mut state = self.state.lock().unwrap();
        if !state.panes.iter().any(|p| p.id == pane_id) {
            return Err(
                anyhow::Error::new(PaneNotFound).context(format!("pane {pane_id} not found"))
            );
        }
        if self.fail_process_info_of.as_deref() == Some(pane_id) {
            bail!("herdr pane process-info timed out");
        }
        state.read_runtime(pane_id)?;
        if let Some((_, process)) = state.foregrounds.iter().find(|(p, _)| p == pane_id) {
            return Ok(vec![process.clone()]);
        }
        let (name, argv) = match state.plugin_pane_ids.iter().any(|p| p == pane_id) {
            true => ("loopherd", vec!["/bin/loopherd".into(), "view".into()]),
            false => ("bash", vec!["/bin/bash".into()]),
        };
        Ok(vec![ForegroundProcess {
            name: name.into(),
            argv: if self.omit_argv { vec![] } else { argv },
        }])
    }

    fn shell_pid(&self, pane_id: &str) -> Result<Option<u32>> {
        self.called();
        let mut state = self.state.lock().unwrap();
        let answers = match &self.fail_shell_pid_of {
            Some((pane, answers)) if pane == pane_id => Some(*answers),
            _ => None,
        };
        if answers.is_some() {
            state.shell_pid_reads += 1;
        }
        if self.fail_shell_pid || answers.is_some_and(|n| state.shell_pid_reads > n) {
            bail!("herdr pane process-info failed");
        }
        state.read_runtime(pane_id)?;
        let closes = match &self.close_after_shell_pid_reads {
            Some((pane, reads)) if pane == pane_id => Some(*reads),
            _ => None,
        };
        if closes.is_some_and(|reads| state.close_after_reads >= reads) {
            state.panes.retain(|p| p.id != pane_id);
            state.agents.retain(|a| a.pane_id != pane_id);
            return Err(
                anyhow::Error::new(PaneNotFound).context(format!("pane {pane_id} not found"))
            );
        }
        if closes.is_some() {
            state.close_after_reads += 1;
        }
        let pane = state.panes.iter().find(|p| p.id == pane_id);
        Ok(pane
            .ok_or_else(|| anyhow!("pane {pane_id} not found"))?
            .shell_pid)
    }

    fn pane_pids_within(&self, pane_id: &str, _: Duration) -> Result<Option<PanePids>> {
        if self.hang_pane_pids {
            self.called();
            return Ok(None);
        }
        let shell = self.shell_pid(pane_id)?;
        let mut state = self.state.lock().unwrap();
        match &mut state.next_foreground_pids {
            Some((pane, 0, pids)) if pane == pane_id => {
                let pids = std::mem::take(pids);
                state.next_foreground_pids = None;
                state.foreground_pids.retain(|(p, _)| p != pane_id);
                state.foreground_pids.push((pane_id.into(), pids));
            }
            Some((pane, reads, _)) if pane == pane_id => *reads -= 1,
            _ => {}
        }
        let set = state.foreground_pids.iter().find(|(p, _)| p == pane_id);
        Ok(Some(PanePids {
            shell,
            foreground: set.map_or_else(|| shell.into_iter().collect(), |(_, pids)| pids.clone()),
        }))
    }

    fn visible_text(&self, pane_id: &str) -> Result<String> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        if self.fail_visible_text {
            bail!("pane read refused");
        }
        let mut state = self.state.lock().unwrap();
        state.read_runtime(pane_id)?;
        Ok(state
            .screens
            .iter()
            .find(|(p, _)| p == pane_id)
            .map(|(_, text)| text.clone())
            .unwrap_or_default())
    }

    fn recent_text(&self, pane_id: &str, lines: usize) -> Result<String> {
        let screen = self.visible_text(pane_id)?;
        let kept: Vec<&str> = screen.lines().collect();
        let from = kept.len().saturating_sub(lines);
        Ok(kept[from..]
            .iter()
            .map(|line| format!("{line}\n"))
            .collect())
    }

    fn create_tab(
        &self,
        workspace_id: &str,
        cwd: &Path,
        label: &str,
        env: &[(&str, &str)],
    ) -> Result<NewTab> {
        self.called();
        self.mutating();
        if self.fail_create_tab {
            bail!("tab create refused");
        }
        if !self.workspaces.iter().any(|w| w.id == workspace_id) {
            bail!("workspace {workspace_id} not found");
        }
        let tab = self.new_tab(workspace_id, cwd, label);
        let mut state = self.state.lock().unwrap();
        let pane = state.panes.last_mut().unwrap();
        pane.polls_until_prompt = self.new_tab_prompt_after;
        let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        state.tab_envs.push((tab.pane_id.clone(), env.collect()));
        Ok(tab)
    }

    fn close_tab(&self, tab_id: &str) -> Result<()> {
        self.called();
        self.mutating();
        if self.fail_close_tab {
            bail!("tab close refused");
        }
        let mut state = self.state.lock().unwrap();
        state.tabs.retain(|t| t.id != tab_id);
        state.panes.retain(|p| p.tab_id != tab_id);
        state.agents.retain(|a| a.tab_id != tab_id);
        Ok(())
    }

    fn split(
        &self,
        pane_id: &str,
        side: Side,
        share: f64,
        cwd: &Path,
        env: &[(&str, &str)],
    ) -> Result<String> {
        self.called();
        self.mutating();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let tab_id = {
            let state = self.state.lock().unwrap();
            let pane = state.panes.iter().find(|p| p.id == pane_id);
            pane.ok_or_else(|| anyhow!("pane {pane_id} not found"))?
                .tab_id
                .clone()
        };
        self.refuse_swap(side)?;
        let new = self.split(&tab_id, cwd);
        let mut state = self.state.lock().unwrap();
        state.splits.push(Split {
            from: pane_id.to_string(),
            pane: new.clone(),
            side,
            share: (share * 1000.0).round() as u32,
            cwd: cwd.to_path_buf(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        });
        Ok(new)
    }

    fn close_pane(&self, pane_id: &str) -> Result<()> {
        self.called();
        self.mutating();
        let mut state = self.state.lock().unwrap();
        let Some(closed) = state.panes.iter().find(|p| p.id == pane_id).cloned() else {
            return Ok(());
        };
        let refocus = match state.focus.as_deref() == Some(pane_id) {
            true => Some(state.focus_after_closing(&closed)),
            false => None,
        };
        if !state
            .panes
            .iter()
            .any(|p| p.tab_id == closed.tab_id && p.id != pane_id)
        {
            state.tabs.retain(|t| t.id != closed.tab_id);
        }
        state.panes.retain(|p| p.id != pane_id);
        state.agents.retain(|a| a.pane_id != pane_id);
        if let Some(focus) = refocus {
            state.focus = focus;
        }
        Ok(())
    }

    fn move_pane(&self, pane_id: &str, to: MoveTo) -> Result<Moved> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let mut state = self.state.lock().unwrap();
        state.moves += 1;
        if let Some((_, reason)) = self.unmoved.as_ref().filter(|(n, _)| *n == state.moves) {
            return Ok(Moved::Unchanged(reason.clone()));
        }
        state.mutations += 1;
        let Some(from) = state.panes.iter().find(|p| p.id == pane_id).cloned() else {
            bail!("pane {pane_id} not found");
        };
        let tab = match to {
            MoveTo::NewTab => {
                state.next_id += 1;
                let n = state.next_id;
                let tab = FakeTab {
                    id: format!("{}:t{n}", from.workspace_id),
                    workspace_id: from.workspace_id.clone(),
                    cwd: from.cwd.clone(),
                    label: n.to_string(),
                };
                state.tabs.push(tab.clone());
                state.roots.push((tab.id.clone(), pane_id.to_string()));
                tab.id
            }
            MoveTo::Beside {
                target,
                tab,
                side,
                share,
            } => {
                if !state
                    .panes
                    .iter()
                    .any(|p| p.id == target && p.tab_id == tab)
                {
                    bail!("pane {target} not found in tab {tab}");
                }
                state.docks.push(Dock {
                    pane: pane_id.into(),
                    target: target.into(),
                    tab: tab.into(),
                    side,
                    share: (share * 1000.0).round() as u32,
                });
                tab.to_string()
            }
        };
        for pane in state.panes.iter_mut().filter(|p| p.id == pane_id) {
            pane.tab_id = tab.clone();
        }
        for agent in state.agents.iter_mut().filter(|a| a.pane_id == pane_id) {
            agent.tab_id = tab.clone();
        }
        let left = state.panes.iter().find(|p| p.tab_id == from.tab_id);
        match left.map(|p| p.id.clone()) {
            Some(left) if state.focus.as_deref() == Some(pane_id) => state.focus = Some(left),
            Some(_) => {}
            None => state.tabs.retain(|t| t.id != from.tab_id),
        }
        Ok(Moved::Changed)
    }

    fn swap_into(&self, _pane_id: &str, _target: &str) -> Result<()> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        if self.fail_swap {
            bail!("herdr pane swap left them in place (not_found)");
        }
        self.mutating();
        Ok(())
    }

    fn start_claude(
        &self,
        name: &str,
        pane_id: &str,
        _timeout: Duration,
        args: &[String],
    ) -> Result<StartOutcome> {
        self.called();
        self.mutating();
        if let Some(on_start) = &self.on_start {
            on_start();
        }
        if self.startup == Startup::Fails {
            bail!("claude exited during startup");
        }
        {
            let mut state = self.state.lock().unwrap();
            let pane = state
                .panes
                .iter_mut()
                .find(|p| p.id == pane_id)
                .ok_or_else(|| anyhow!("pane {pane_id} not found"))?;
            if !pane.at_prompt || pane.polls_until_prompt != Some(0) {
                bail!("pane {pane_id} is not at a shell prompt");
            }
            pane.at_prompt = false;
            let tab_id = pane.tab_id.clone();
            let resumed = args
                .iter()
                .position(|a| a == "--resume")
                .and_then(|i| args.get(i + 1))
                .cloned();
            state.started.push(Started {
                name: name.to_string(),
                pane_id: pane_id.to_string(),
                args: args.to_vec(),
            });
            state.agents.push(Agent {
                name: Some(name.to_string()),
                pane_id: pane_id.to_string(),
                tab_id,
                status: AgentStatus::Unknown,
                session_id: resumed,
                launch_pending: false,
                cwd: None,
                title: None,
                display_agent: None,
            });
        }
        {
            let mut state = self.state.lock().unwrap();
            state.sessionless_gets = self.session_after_gets;
            state.agent_unreadable = self.agent_get_fails_after_start;
            state.failed_gets = self.failed_gets_after_start;
        }
        match self.startup {
            Startup::ReadyThenExits => {
                self.set_status(name, AgentStatus::Idle);
                let agent = self.find(name)?;
                self.remove_agent(name);
                Ok(StartOutcome::Ready(agent))
            }
            Startup::Ready => {
                self.set_status(name, AgentStatus::Idle);
                let mut agent = self.find(name)?;
                if self.session_after_gets > 0 || self.ready_without_session {
                    agent.session_id = None;
                }
                Ok(StartOutcome::Ready(agent))
            }

            Startup::BlockedThenIdle | Startup::BlockedThenExits | Startup::BlockedForever => {
                self.set_status(name, AgentStatus::Blocked);
                Ok(StartOutcome::Blocked)
            }
            Startup::Hangs => bail!("timed out waiting for agent readiness"),
            Startup::Fails => unreachable!(),
        }
    }

    fn wait(&self, name: &str, until: &[AgentStatus], _timeout: Duration) -> Result<WaitOutcome> {
        self.called();
        if self.fail_wait {
            bail!("wait refused");
        }
        if self.startup == Startup::BlockedThenIdle
            && self.find(name)?.status == AgentStatus::Blocked
        {
            self.set_status(name, AgentStatus::Idle);
        }
        if self.startup == Startup::BlockedThenExits {
            self.remove_agent(name);
        }
        let status = self.find(name)?.status;
        Ok(if until.contains(&status) {
            if self.dialog_after_wait {
                self.set_status(name, AgentStatus::Blocked);
            }
            WaitOutcome::Reached
        } else {
            WaitOutcome::TimedOut
        })
    }

    fn prompt(&self, name: &str, text: &str) -> Result<()> {
        self.called();
        self.mutating();
        if let Some(on_prompt) = &self.on_prompt {
            on_prompt(text);
        }
        if self.dialog_before_prompt {
            self.set_status(name, AgentStatus::Blocked);
        }
        if self.exit_on_prompt {
            self.remove_agent(name);
            bail!("agent {name} exited");
        }
        let agent = self.find(name)?;
        self.state.lock().unwrap().prompt_runtime(&agent.pane_id)?;
        if agent.status == AgentStatus::Blocked {
            return Err(
                anyhow::Error::new(AgentBlocked).context(format!("agent {name} is blocked"))
            );
        }
        if self.fail_prompt {
            bail!("prompt refused");
        }
        self.state
            .lock()
            .unwrap()
            .prompts
            .push((name.to_string(), text.to_string()));
        self.enter(name, text)?;
        if self.state.lock().unwrap().turn_ends_on_prompt {
            self.set_status(name, AgentStatus::Done);
        }
        if self.prompt_opens_dialog {
            self.set_status(name, AgentStatus::Blocked);
        }
        let next = self.state.lock().unwrap().screen_on_prompt.take();
        if let Some((pane, screen)) = next {
            self.set_screen(&pane, &screen);
        }
        if self.fail_prompt_after_delivery {
            bail!("prompt timed out");
        }
        Ok(())
    }

    fn submit(&self, name: &str) -> Result<()> {
        self.called();
        self.mutating();
        self.find(name)?;
        let mut state = self.state.lock().unwrap();
        state.submits.push(name.to_string());
        let typed = state.typed.iter().position(|(n, _)| n == name);
        let text = typed.map(|at| state.typed.remove(at).1);
        drop(state);
        match text {
            Some(text) => self.enter(name, &text),
            None => Ok(()),
        }
    }

    fn focus(&self, pane_id: &str) -> Result<()> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        if self.fail_focus || self.fail_focus_of.as_deref() == Some(pane_id) {
            bail!("focus failed");
        }
        if !self
            .state
            .lock()
            .unwrap()
            .agents
            .iter()
            .any(|a| a.pane_id == pane_id)
        {
            bail!("no agent in pane {pane_id}");
        }
        let mut state = self.state.lock().unwrap();
        state.focused.push(pane_id.to_string());
        state.focus = Some(pane_id.to_string());
        Ok(())
    }

    fn focused_pane(&self) -> Result<Option<String>> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        Ok(self.state.lock().unwrap().focus.clone())
    }

    fn focus_plugin_pane(&self, pane_id: &str) -> Result<()> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let mut state = self.state.lock().unwrap();
        if !state.plugin_pane_ids.iter().any(|p| p == pane_id) {
            bail!("plugin pane not found (plugin_pane_not_found)");
        }
        let tab = state
            .panes
            .iter()
            .find(|p| p.id == pane_id)
            .unwrap()
            .tab_id
            .clone();
        state.visible_tab = Some(tab);
        state.focused.push(pane_id.to_string());
        state.focus = Some(pane_id.to_string());
        Ok(())
    }

    fn open_plugin_pane(
        &self,
        entrypoint: &str,
        placement: &Placement,
        env: &[(&str, &str)],
    ) -> Result<Landed> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let mut state = self.state.lock().unwrap();
        match placement {
            Placement::Manifest if state.refuse_popup => {
                bail!("herdr plugin pane open: another modal is open (ui_busy)")
            }
            Placement::Split { pane, .. } if !state.panes.iter().any(|p| p.id == *pane) => {
                bail!("herdr plugin pane open: pane {pane} not found (pane_not_found)")
            }
            _ => {}
        }
        if let Placement::Split {
            pane,
            side,
            share,
            focus,
        } = placement
        {
            super::split_resize(*side, *share)?;
            if !self.unnamed_plugin_panes {
                self.refuse_swap(*side)?;
            }
            let target = state.panes.iter().find(|p| p.id == *pane).unwrap().clone();
            state.next_id += 1;
            let id = format!("{}:p{}", target.workspace_id, state.next_id);
            state.panes.push(FakePane {
                id: id.clone(),
                label: Some(manifest_title(entrypoint)),
                shell_pid: None,
                ..target.clone()
            });
            state.plugin_pane_ids.push(id);
            if *focus {
                state.visible_tab = Some(target.tab_id);
            }
        }
        let mut env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        env.sort();
        state
            .plugin_panes
            .push((entrypoint.to_string(), placement.clone(), env));
        Ok(match placement {
            Placement::Split { side, .. } if self.unnamed_plugin_panes && side.swaps() => {
                Landed::Unswapped("herdr named no plugin pane".into())
            }
            _ => Landed::AsPlaced,
        })
    }

    fn rename_agent(&self, pane_id: &str, name: &str) -> Result<crate::herdr::Renamed> {
        use crate::herdr::Renamed;
        self.called();
        self.mutating();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let mut state = self.state.lock().unwrap();
        state.renames.push((pane_id.into(), name.into()));
        let agents = &mut state.agents;
        if let Some(holder) = agents
            .iter()
            .find(|a| a.name.as_deref() == Some(name) && a.pane_id != pane_id)
        {
            return Ok(Renamed::Taken(format!(
                "agent name {name} is already used by pane {}",
                holder.pane_id
            )));
        }
        let Some(agent) = agents.iter_mut().find(|a| a.pane_id == pane_id) else {
            bail!("herdr agent rename: agent {pane_id} not found (agent_not_found)");
        };
        if agent.launch_pending {
            return Ok(Renamed::LaunchPending);
        }
        agent.name = Some(name.into());
        Ok(Renamed::Done)
    }

    fn label_pane(&self, pane_id: &str, label: Option<&str>) -> Result<()> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        let mut state = self.state.lock().unwrap();
        state.label_calls += 1;
        state.labels.retain(|(p, _)| p != pane_id);
        if let Some(label) = label {
            state.labels.push((pane_id.to_string(), label.to_string()));
        }
        // As herdr does: the label is display metadata on the pane's agent, never its status.
        for agent in state.agents.iter_mut().filter(|a| a.pane_id == pane_id) {
            agent.display_agent = label.map(str::to_string);
        }
        Ok(())
    }

    fn plugin(&self, id: &str, _timeout: Duration) -> Result<Option<Plugin>> {
        self.called();
        if self.is_down() {
            bail!("herdr server not running");
        }
        Ok(self.loopherd_plugin.clone().filter(|_| id == "loopherd"))
    }

    fn unasked_socket(&self) -> Option<PathBuf> {
        self.socket.clone()
    }

    fn socket(&self) -> Option<PathBuf> {
        self.called();
        self.socket.clone()
    }

    fn server(&self, _timeout: Duration) -> Result<Server> {
        self.called();
        if self.fail_server {
            bail!("herdr status server --json failed: boom");
        }
        let socket = self.socket.clone();
        Ok(match (&self.server, self.is_down()) {
            (Some(server), _) => server.clone(),
            (None, true) => Server::NotRunning { socket },
            (None, false) => Server::Running {
                socket,
                version: Some(self.version.clone()),
            },
        })
    }
}

/// How [`FakeSubscriber`] refuses its next subscribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    PaneNotFound,
    Failed,
}

/// Which of the herd view's connections a [`FakeSubscriber`] call means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Lifecycle,
    Status,
}

struct FakeConnection {
    subscriptions: Vec<Subscription>,
    on_push: Arc<OnPush>,
    closed: Arc<AtomicBool>,
}

#[derive(Default)]
struct Subscriptions {
    refusals: VecDeque<Refusal>,
    /// When set, the only panes herdr has: a status subscribe naming any other is refused.
    panes: Option<Vec<String>>,
    connections: Vec<FakeConnection>,
    attempts: usize,
}

/// In-memory `events.subscribe`. Like the socket, a connection pushes
/// [`Pushed::Ended`] once, when it ends or is dropped.
#[derive(Clone, Default)]
pub struct FakeSubscriber(Arc<Mutex<Subscriptions>>);

impl FakeSubscriber {
    pub fn refuse_next(&self, refusal: Refusal) {
        self.0.lock().unwrap().refusals.push_back(refusal);
    }

    /// herdr has only `panes`, and refuses a subscribe naming another, as it does a closed pane.
    pub fn only_panes(&self, panes: &[&str]) {
        self.0.lock().unwrap().panes = Some(panes.iter().map(|p| p.to_string()).collect());
    }

    /// Every subscribe so far, refused or not.
    pub fn attempts(&self) -> usize {
        self.0.lock().unwrap().attempts
    }

    /// The subscriptions of each open connection, oldest first.
    pub fn open(&self) -> Vec<Vec<Subscription>> {
        let state = self.0.lock().unwrap();
        state
            .connections
            .iter()
            .filter(|c| !c.closed.load(Ordering::SeqCst))
            .map(|c| c.subscriptions.clone())
            .collect()
    }

    /// Pushes an event on the open `which` connection.
    pub fn push(&self, which: Which) {
        (self.find(which).on_push)(Pushed::Event);
    }

    /// Ends the open `which` connection, as `events_lost` or a hang-up does.
    pub fn end(&self, which: Which) {
        let connection = self.find(which);
        connection.closed.store(true, Ordering::SeqCst);
        (connection.on_push)(Pushed::Ended);
    }

    fn find(&self, which: Which) -> FakeHandle {
        let state = self.0.lock().unwrap();
        let connection = state
            .connections
            .iter()
            .rev()
            .filter(|c| !c.closed.load(Ordering::SeqCst))
            .find(|c| {
                let status = c
                    .subscriptions
                    .iter()
                    .any(|s| matches!(s, Subscription::AgentStatusChanged(_)));
                status == (which == Which::Status)
            })
            .unwrap_or_else(|| panic!("no open {which:?} connection"));
        FakeHandle {
            on_push: connection.on_push.clone(),
            closed: connection.closed.clone(),
        }
    }
}

/// Lets a push run without holding the lock, as the subscriber's callback may.
struct FakeHandle {
    on_push: Arc<OnPush>,
    closed: Arc<AtomicBool>,
}

impl Subscriber for FakeSubscriber {
    fn subscribe(&self, subscriptions: &[Subscription], on_push: OnPush) -> Result<Connection> {
        let mut state = self.0.lock().unwrap();
        state.attempts += 1;
        match state.refusals.pop_front() {
            Some(Refusal::PaneNotFound) => bail!(PaneNotFound),
            Some(Refusal::Failed) => bail!("fake refusal"),
            None => {}
        }
        if let Some(panes) = &state.panes {
            let closed = subscriptions.iter().any(
                |s| matches!(s, Subscription::AgentStatusChanged(pane) if !panes.contains(pane)),
            );
            if closed {
                bail!(PaneNotFound);
            }
        }
        let on_push = Arc::new(on_push);
        let closed = Arc::new(AtomicBool::new(false));
        state.connections.push(FakeConnection {
            subscriptions: subscriptions.to_vec(),
            on_push: on_push.clone(),
            closed: closed.clone(),
        });
        Ok(Connection::new(move || {
            if !closed.swap(true, Ordering::SeqCst) {
                on_push(Pushed::Ended);
            }
        }))
    }
}

/// The title the plugin manifest gives pane `entrypoint`, which herdr shows as its label.
fn manifest_title(entrypoint: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("herdr-plugin/herdr-plugin.toml");
    let manifest: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
    let panes = manifest["panes"].as_array().unwrap();
    let pane = panes.iter().find(|p| p["id"].as_str() == Some(entrypoint));
    let title = pane.unwrap_or_else(|| panic!("no manifest pane {entrypoint}"))["title"].as_str();
    title.unwrap().to_string()
}
