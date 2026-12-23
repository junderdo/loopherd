//! Bringing up the shepherd from the herd view: its pane when it's alive,
//! else a new one split off the view's on the side `view.layout` picks.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::authority::ShepherdRecord;
use crate::context::{SHEPHERD, is_shepherd};
use crate::herdr::{
    Agent, AgentStatus, DockStep, Herdr, Side, StartOutcome, WaitOutcome, dock,
    wait_for_shell_prompt,
};
use crate::ledger::Process;
use crate::process::{self, Procs};
use crate::prompt::{self, Delivery, Unsubmitted};
use crate::shepherd_resume::{NewResume, Place};
use crate::view_pane::{self, Layout};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Summoned {
    Focused(String),
    Started(String),
    /// Started in the pane, which then couldn't be focused, for the reason given.
    Unfocused(String, String),
    /// Started in the pane, whose start prompt wasn't sent or submitted, or
    /// isn't sure to have been, for the reason given.
    Unprompted(String, String),
    /// The recorded shepherd's Claude still runs, but not in a pane of this
    /// herdr that the view can focus, so nothing starts.
    Elsewhere(Place),
    /// No live shepherd, and the view has no pane to split, as in a popup.
    NoPane,
}

/// The view's own pane, which a shepherd started from the view splits off,
/// in `cwd`, with `env` for loopherd's state and config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewPane {
    pub pane: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
}

const SHELL_TIMEOUT: Duration = Duration::from_secs(30);
const SHELL_POLL: Duration = Duration::from_millis(50);
const START_TIMEOUT: Duration = Duration::from_secs(60);

const START_PROMPT: &str = "You're the loopherd shepherd. Run `loopherd --skill`, then its Shepherd section, \
     `loopherd --skill --section shepherd`, and follow them: feed the herds, watch them, verify members' work, and clean up after merges.";

const TELL_FRESH_START: &str = "to run `loopherd --skill` and follow it as the shepherd";

/// Focuses the live shepherd, or starts one beside the view's pane as
/// `layout` places it; `None` is a view with no pane of its own. A failed
/// start closes the pane it split.
pub fn summon(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
    view: Option<&ViewPane>,
    layout: Layout,
) -> Result<Summoned> {
    let pane = match live_shepherd(herdr, procs, shepherd)? {
        Live::Here(pane) => pane,
        Live::Elsewhere(place) => return Ok(Summoned::Elsewhere(place)),
        Live::Gone => return start_beside(herdr, shepherd, view, layout),
    };
    herdr.focus(&pane)?;
    Ok(Summoned::Focused(pane))
}

/// Where the live shepherd runs, as the herd view's `s` finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Live {
    /// In this pane of this herdr.
    Here(String),
    /// Its recorded Claude runs, but not in a pane of this herdr.
    Elsewhere(Place),
    Gone,
}

/// What an agent list and `shepherd`'s record tell of where it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sighting {
    Told(Live),
    /// Its Claude has exited, but the shell it ran in is alive and an agent is
    /// in its pane; the shepherd's only while herdr still runs `shell` there.
    InShell {
        pane: String,
        shell: Process,
    },
}

/// The agent named as `shepherd`'s record is, else the place that record
/// holds, while its Claude, or the shell it ran in, is alive (D82, D88) and
/// herdr doesn't name the agent there another shepherd.
pub fn live_shepherd(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
) -> Result<Live> {
    let agents = herdr.agents()?;
    // An unreadable record places no shepherd, so it can't stop one starting.
    let sighting =
        sight(&agents, &|| herdr.socket(), procs, shepherd).unwrap_or(Sighting::Told(Live::Gone));
    Ok(match sighting {
        Sighting::Told(live) => live,
        Sighting::InShell { pane, shell } => match herdr.shell_pid(&pane)? == Some(shell.pid) {
            true => Live::Here(pane),
            false => Live::Gone,
        },
    })
}

/// [`live_shepherd`] as far as `agents` alone can tell, asking herdr nothing
/// but its `socket`. Fails when the record can't be read.
pub fn sight(
    agents: &[Agent],
    socket: &dyn Fn() -> Option<PathBuf>,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
) -> Result<Sighting> {
    let named = |a: &&Agent| a.name.as_deref() == Some(shepherd.name());
    if let Some(agent) = agents.iter().find(named) {
        return Ok(Sighting::Told(Live::Here(agent.pane_id.clone())));
    }
    let Some((place, shell)) = shepherd.recorded_place()? else {
        return Ok(Sighting::Told(Live::Gone));
    };
    let here = socket().as_deref() == Some(place.socket.as_path())
        && agents.iter().any(|a| a.pane_id == place.pane);
    let claude_runs = process::live(procs, Some(place.process)).is_some();
    if here && named_other_than(agents, &place.pane, shepherd.name()) {
        return Ok(Sighting::Told(Live::Gone));
    }
    Ok(match (here, claude_runs, process::live(procs, shell)) {
        (true, true, _) => Sighting::Told(Live::Here(place.pane)),
        (false, true, _) => Sighting::Told(Live::Elsewhere(place)),
        // The shell outlives a Claude restarted in it; a pane id reused later runs another.
        (true, false, Some(shell)) => Sighting::InShell {
            pane: place.pane,
            shell,
        },
        _ => Sighting::Told(Live::Gone),
    })
}

/// Whether herdr names the agent in `pane` a shepherd other than `name`,
/// whose record may still place it there from before a claim.
pub fn named_other_than(agents: &[Agent], pane: &str, name: &str) -> bool {
    let named = agents.iter().find(|a| a.pane_id == pane);
    named
        .and_then(|a| a.name.as_deref())
        .is_some_and(|other| other != name && is_shepherd(other))
}

/// Why no live shepherd can be focused in this herdr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoShepherd {
    pub why: String,
    /// It runs in another herdr, which is worth a warning wherever focus goes.
    pub elsewhere: bool,
}

/// The pane of the live shepherd in this herdr, as [`live_shepherd`] finds it.
pub fn shepherd_here(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
) -> Result<String, NoShepherd> {
    let none = |why: String, elsewhere| Err(NoShepherd { why, elsewhere });
    match live_shepherd(herdr, procs, shepherd) {
        Ok(Live::Here(pane)) => Ok(pane),
        Ok(Live::Elsewhere(place)) => none(
            format!(
                "the shepherd runs outside this herdr, in pane {}",
                place.pane
            ),
            true,
        ),
        Ok(Live::Gone) => none("no live shepherd".into(), false),
        Err(e) => none(format!("find the shepherd: {e:#}"), false),
    }
}

/// Whether the human is looking at `pane`, by herdr's focused pane.
pub fn human_on(herdr: &dyn Herdr, pane: &str) -> Result<bool> {
    Ok(herdr.focused_pane()?.as_deref() == Some(pane))
}

/// What [`hand_back`] did with focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handback {
    Focused(String),
    /// The human had moved on from this pane, so focus stays where they are.
    LeftAlone(String),
    /// The human is still on the pane, or may be, but no shepherd took focus, for the reason given.
    Unfocused(String),
}

impl std::fmt::Display for Handback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Handback::Focused(pane) => write!(f, "focused the shepherd's pane {pane}"),
            Handback::LeftAlone(pane) => {
                write!(f, "left focus alone: the human is no longer in pane {pane}")
            }
            Handback::Unfocused(why) => write!(
                f,
                "focused no shepherd: {why}; the human switches back themselves"
            ),
        }
    }
}

/// Focuses the live shepherd only while the human is still on `pane`: an
/// attended member finishing after the human moved on mustn't pull them back.
pub fn hand_back(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
    pane: &str,
) -> Handback {
    match human_on(herdr, pane) {
        Ok(true) => {}
        Ok(false) => return Handback::LeftAlone(pane.into()),
        Err(e) => return Handback::Unfocused(format!("read the focused pane: {e:#}")),
    }
    let live = match shepherd_here(herdr, procs, shepherd) {
        Ok(live) => live,
        Err(none) => return Handback::Unfocused(none.why),
    };
    match herdr.focus(&live) {
        Ok(()) => Handback::Focused(live),
        Err(e) => Handback::Unfocused(format!("focus {live}: {e:#}")),
    }
}

/// The shepherd the herd view's `s` brings up: the one `herd`'s file names,
/// else the one the herds holding `cwd` all name, else the default (D336).
pub fn shepherd_for(paths: &crate::herd::Paths, herd: Option<&str>, cwd: &Path) -> String {
    let herds = crate::herd::shepherds(paths).map_or(vec![], |(herds, _)| herds);
    if let Some(selected) = herd.and_then(|herd| herds.iter().find(|h| h.herd == herd)) {
        return selected.shepherd.clone();
    }
    crate::shepherd_claim::shepherd_of_cwd(&herds, cwd).unwrap_or_else(|_| SHEPHERD.into())
}

/// Starts a shepherd split off `view`'s pane; `NoPane` without one.
fn start_beside(
    herdr: &dyn Herdr,
    shepherd: &dyn ShepherdRecord,
    view: Option<&ViewPane>,
    layout: Layout,
) -> Result<Summoned> {
    let Some(view) = view else {
        return Ok(Summoned::NoPane);
    };
    let env: Vec<(&str, &str)> = view
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let pane = herdr.split(
        &view.pane,
        layout.shepherd_side(),
        1.0 - view_pane::SHARE,
        &view.cwd,
        &env,
    )?;
    let unprompted = match start_in(herdr, shepherd, &pane) {
        Ok(unprompted) => unprompted,
        Err(e) => {
            let _ = herdr.close_pane(&pane);
            return Err(e);
        }
    };
    match (herdr.focus(&pane), unprompted) {
        (Ok(()), None) => Ok(Summoned::Started(pane)),
        (Ok(()), Some(why)) => Ok(Summoned::Unprompted(pane, why)),
        (Err(e), None) => Ok(Summoned::Unfocused(pane, format!("{e:#}"))),
        (Err(e), Some(why)) => Ok(Summoned::Unprompted(
            pane,
            format!("{why}; focus failed: {e:#}"),
        )),
    }
}

/// Starts the shepherd in a new tab of `workspace`, closing the tab when the
/// start fails; gives its pane, and why it got no prompt, if it didn't.
pub fn start_in_tab(
    herdr: &dyn Herdr,
    shepherd: &dyn ShepherdRecord,
    workspace: &str,
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<(String, Option<String>)> {
    let tab = herdr.create_tab(workspace, cwd, shepherd.name(), env)?;
    match start_in(herdr, shepherd, &tab.pane_id) {
        Ok(unprompted) => Ok((tab.pane_id, unprompted)),
        Err(e) => {
            let _ = herdr.close_tab(&tab.tab_id);
            Err(e)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Switch {
    Switched(Layout),
    /// Nothing moved, for the reason given.
    Unswitched(String),
}

/// Moves the live shepherd's pane, as `summon` finds it, when it shares the
/// view's tab, from `from` to the other layout, without restarting either
/// pane. A failed move says where it left the shepherd.
pub fn switch_layout(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
    view: Option<&ViewPane>,
    from: Layout,
) -> Result<Switch> {
    let Some(view) = view else {
        return Ok(Switch::Unswitched(
            "the view is in a popup, with no split to switch".into(),
        ));
    };
    let live = match live_shepherd(herdr, procs, shepherd)? {
        Live::Here(pane) => pane,
        Live::Elsewhere(place) => {
            return Ok(Switch::Unswitched(format!(
                "the shepherd runs in pane {} of another herdr",
                place.pane
            )));
        }
        Live::Gone => {
            return Ok(Switch::Unswitched(
                "no live shepherd to switch the layout with".into(),
            ));
        }
    };
    let view_tab = herdr.pane(&view.pane)?.tab_id;
    if herdr.pane(&live)?.tab_id != view_tab {
        return Ok(Switch::Unswitched(format!(
            "the shepherd's pane {live} isn't in the view's tab"
        )));
    }
    let to = from.other();
    let side = to.shepherd_side();
    if let Err(failed) = dock(herdr, &live, &view.pane, side, 1.0 - view_pane::SHARE) {
        let e = (failed.error).context(format!("move the shepherd's pane {live}"));
        let left = match failed.at {
            DockStep::Swap => Some(format!(
                "the shepherd is left {} the view; press v to try again",
                match side {
                    Side::Left => "right of",
                    _ => "below",
                }
            )),
            DockStep::MoveOut | DockStep::MoveBack => left_in(herdr, &live, &view_tab),
        };
        return Err(match left {
            Some(left) => anyhow!("{e:#}; {left}"),
            None => e,
        });
    }
    Ok(Switch::Switched(to))
}

/// Which tab a failed move left the shepherd's `pane` in, when herdr can say.
fn left_in(herdr: &dyn Herdr, pane: &str, view_tab: &str) -> Option<String> {
    let pane = herdr.pane(pane).ok()?;
    if pane.tab_id == view_tab {
        return Some("the shepherd is still in the view's tab".into());
    }
    let tabs = herdr.tabs_in(&pane.workspace_id).ok()?;
    let tab = tabs.iter().find(|t| t.id == pane.tab_id)?;
    Some(format!(
        "the shepherd is left alone in tab {}; s focuses it",
        tab.label
    ))
}

/// Starts the shepherd in `pane`, then prompts it once herdr sees it idle:
/// a Claude given its prompt at launch isn't idle until that turn ends, so
/// the start would time out. `Some` says why a started shepherd got no prompt,
/// or may not have, and what to tell it; the handoff is given back only when
/// it wasn't sent, and when the start fails.
fn start_in(
    herdr: &dyn Herdr,
    shepherd: &dyn ShepherdRecord,
    pane: &str,
) -> Result<Option<String>> {
    let name = shepherd.name();
    wait_for_shell_prompt(herdr, pane, SHELL_TIMEOUT, SHELL_POLL)?;
    let resume = shepherd.new_resume(herdr.socket().as_deref())?;
    let prompt = resume
        .as_ref()
        .map_or(START_PROMPT, |r| &r.prompt)
        .to_string();
    let deadline = Instant::now() + START_TIMEOUT;
    let prompted = match herdr.start_claude(name, pane, START_TIMEOUT, &[]) {
        Ok(StartOutcome::Ready(_)) => send_prompt(herdr, name, pane, &prompt, ""),
        Ok(StartOutcome::Blocked) => match wait_out_dialog(herdr, name, pane, deadline) {
            Ok(None) => send_prompt(herdr, name, pane, &prompt, " after a dialog"),
            Ok(Some(why)) => Ok(Sent::Not(why)),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    let sent = match prompted {
        Ok(sent) => sent,
        Err(e) => return Err(give_back(shepherd, resume, e)),
    };
    // Unless it was not sent, the prompt may have been taken, so the handoff stays used.
    let unprompted = match sent {
        Sent::Taken => {
            let Err(e) = prompt::ensure_submitted(herdr, name, pane, &prompt, false) else {
                return Ok(None);
            };
            if e.downcast_ref::<Unsubmitted>()
                .is_some_and(Unsubmitted::in_box)
            {
                return Ok(Some(format!("{e:#}")));
            }
            return Ok(Some(format!(
                "{e:#}; if it didn't take its prompt, tell it {}",
                tell_resume(resume.as_ref())
            )));
        }
        Sent::JudgedFromBlock(failed) => {
            let handoff_used = if resume.is_some() {
                ", so the handoff stays used"
            } else {
                ""
            };
            return Ok(Some(format!(
                "{failed}, and a dialog showed after it, taken as raised by the \
                 prompt{handoff_used}; if it didn't take its prompt, tell it {}",
                tell_resume(resume.as_ref())
            )));
        }
        Sent::Not(unprompted) => unprompted,
    };
    let Some(resume) = resume else {
        return Ok(Some(format!(
            "{unprompted}, so it got no prompt; tell it {TELL_FRESH_START}"
        )));
    };
    let (handoff, read) = (resume.handoff.clone(), resume.read.clone());
    let (given_back, at) = match shepherd.undo_resume(resume) {
        Ok(()) => (String::new(), handoff),
        // A failed undo can leave the handoff either side of its move back.
        Err(undo) => (
            format!(", and the handoff wasn't given back: {undo:#}"),
            if read.exists() { read } else { handoff },
        ),
    };
    Ok(Some(format!(
        "{unprompted}, so it got no prompt{given_back}; tell it \
         `continue as the loopherd shepherd from {}`",
        at.display()
    )))
}

/// What the shepherd should be told to pick up where `resume` left off.
fn tell_resume(resume: Option<&NewResume>) -> String {
    match resume {
        Some(resume) => format!(
            "`continue as the loopherd shepherd from {}`",
            resume.read.display()
        ),
        None => TELL_FRESH_START.to_string(),
    }
}

/// How the shepherd's start prompt went; each `String` says how its call failed.
enum Sent {
    Taken,
    /// Taken only because the agent blocked after the call failed.
    JudgedFromBlock(String),
    Not(String),
}

/// Prompts the shepherd. A failed call that reached Claude anyway counts as
/// taken, and one that leaves the agent gone is an error, as the pane holds
/// only a shell then.
fn send_prompt(
    herdr: &dyn Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    after: &str,
) -> Result<Sent> {
    let Err(e) = herdr.prompt(name, prompt) else {
        return Ok(Sent::Taken);
    };
    if !listed(herdr, name) {
        return Err(e.context(format!(
            "the shepherd's agent is gone after its prompt failed{after}"
        )));
    }
    let failed = format!("its prompt failed{after}: {e:#}");
    Ok(match prompt::delivered(herdr, name, pane, prompt, &e) {
        Delivery::Seen => Sent::Taken,
        Delivery::JudgedFromBlock => Sent::JudgedFromBlock(failed),
        Delivery::Missed => Sent::Not(failed),
    })
}

/// Whether herdr still lists the shepherd's agent `name`; a Claude that
/// exited, or a herdr that stopped answering, leaves only a shell in its pane.
fn listed(herdr: &dyn Herdr, name: &str) -> bool {
    herdr
        .agents()
        .is_ok_and(|agents| agents.iter().any(|a| a.name.as_deref() == Some(name)))
}

/// `e`, once the handoff of a start that failed is given back.
fn give_back(
    shepherd: &dyn ShepherdRecord,
    resume: Option<NewResume>,
    e: anyhow::Error,
) -> anyhow::Error {
    match resume.map(|r| shepherd.undo_resume(r)).transpose() {
        Ok(_) => e,
        Err(undo) => e.context(format!("and the handoff wasn't given back: {undo:#}")),
    }
}

/// Shows the dialog a blocked start waits on, and waits for the human to
/// clear it before `deadline`; `Some` says why it wasn't cleared. The pane
/// stays while herdr lists the agent: the human may be answering in it.
fn wait_out_dialog(
    herdr: &dyn Herdr,
    name: &str,
    pane: &str,
    deadline: Instant,
) -> Result<Option<String>> {
    let _ = herdr.focus(pane);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let why = match herdr.wait(name, &[AgentStatus::Idle], remaining) {
        Ok(WaitOutcome::Reached) => return Ok(None),
        Ok(WaitOutcome::TimedOut) => format!(
            "it still waited on a dialog after {}s",
            START_TIMEOUT.as_secs()
        ),
        Err(e) => format!("waiting on its dialog failed: {e:#}"),
    };
    if !listed(herdr, name) {
        return Err(anyhow!(
            "the shepherd's agent is gone after its dialog: {why}"
        ));
    }
    Ok(Some(why))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herdr::Side;
    use crate::herdr::fake::Startup;
    use crate::herdr::fake::{Dock, FAKE_SOCKET, FakeHerdr, Split};
    use crate::ledger::Process;
    use crate::process::{FakeProcs, PANE_SHELL};
    use crate::subagent_view::screens::MAIN_VIEW;

    fn view_pane(pane: &str) -> ViewPane {
        ViewPane {
            pane: pane.into(),
            cwd: "/repo".into(),
            env: vec![("XDG_STATE_HOME".into(), "/state".into())],
        }
    }

    /// The Claude process [`recorded_at`] records, still running.
    fn shepherd_alive() -> FakeProcs {
        let mut procs = FakeProcs::default();
        procs.add(4242, "/usr/bin/claude", 1, 7);
        procs
    }

    fn recorded(state: &Path, pane: &str, socket: &str) {
        recorded_at(state, pane, socket, "2026-11-19T09:00:00Z");
    }

    fn recorded_at(state: &Path, pane: &str, socket: &str, at: &str) {
        recorded_as(SHEPHERD, state, pane, socket, at);
    }

    fn recorded_as(name: &str, state: &Path, pane: &str, socket: &str, at: &str) {
        let place = Place {
            pane: pane.into(),
            socket: socket.into(),
            process: Process {
                pid: 4242,
                start: 7,
            },
        };
        let at = humantime::parse_rfc3339(at).unwrap();
        EmbeddedAuthority::at(state)
            .shepherd()
            .of(name)
            .record(&place, None, "s1", at)
            .unwrap();
    }

    fn handed_off(state: &Path, written: &str) -> std::path::PathBuf {
        handed_off_as(SHEPHERD, state, written)
    }

    fn handed_off_as(name: &str, state: &Path, written: &str) -> std::path::PathBuf {
        let path = state.join(format!("handoffs/{name}/handoff.md"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "## State\n").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(humantime::parse_rfc3339(written).unwrap())
            .unwrap();
        path
    }

    /// The first prompt of the shepherd `summon` starts below a fresh view
    /// pane, with the recorded Claude gone.
    fn started_prompt(state: &Path) -> String {
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);
        summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();
        let [(name, prompt)] = herdr.prompts().try_into().unwrap();
        assert_eq!(name, "shepherd");
        prompt
    }

    #[test]
    fn a_live_agent_named_shepherd_is_focused_and_nothing_starts() {
        let state = tempfile::tempdir().unwrap();
        let herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p5");

        let summoned = summon(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane("w1:p1")),
            Layout::Stacked,
        )
        .unwrap();

        assert_eq!(summoned, Summoned::Focused("w1:p5".into()));
        assert_eq!(herdr.focused(), vec!["w1:p5"]);
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn a_named_shepherds_live_agent_is_focused_over_the_defaults() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main"), ("w7", "caelum")])
            .with_live_agent(Some("shepherd"), None, "w1:p5")
            .with_live_agent(Some("shepherd-caelum"), None, "w7:pZ");

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            &*EmbeddedAuthority::at(state.path())
                .shepherd()
                .of("shepherd-caelum"),
            Some(&view_pane("w1:p1")),
            Layout::Stacked,
        )
        .unwrap();

        assert_eq!(summoned, Summoned::Focused("w7:pZ".into()));
        assert_eq!(herdr.focused(), vec!["w7:pZ"]);
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn with_no_live_named_shepherd_one_starts_under_its_name_resuming_from_its_handoff() {
        let state = tempfile::tempdir().unwrap();
        let caelum = "shepherd-caelum";
        recorded_as(
            caelum,
            state.path(),
            "w1:p7",
            FAKE_SOCKET,
            "2026-11-19T09:00:00Z",
        );
        handed_off_as(caelum, state.path(), "2026-11-19T09:05:00Z");
        let herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p5");
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            &*EmbeddedAuthority::at(state.path()).shepherd().of(caelum),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane.clone()));
        let [(name, prompt)] = herdr.prompts().try_into().unwrap();
        assert_eq!(name, caelum);
        assert!(
            prompt.contains("You are the loopherd shepherd shepherd-caelum"),
            "{prompt}"
        );
        assert!(
            prompt.contains("handoffs/shepherd-caelum/prev.md"),
            "{prompt}"
        );
        let [started] = herdr.started().try_into().unwrap();
        assert_eq!(
            (started.name.as_str(), started.pane_id),
            (caelum, split.pane)
        );
    }

    #[test]
    fn the_recorded_shepherd_pane_with_a_live_agent_is_focused() {
        let state = tempfile::tempdir().unwrap();
        recorded(state.path(), "w1:p7", FAKE_SOCKET);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, Some("s2"), "w1:p7");

        let summoned = summon(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane("w1:p1")),
            Layout::Stacked,
        )
        .unwrap();

        assert_eq!(summoned, Summoned::Focused("w1:p7".into()));
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn a_recorded_pane_herdr_names_another_shepherds_is_left_alone_and_one_starts() {
        for (name, other) in [
            (SHEPHERD, "shepherd-caelum"),
            ("shepherd-caelum", SHEPHERD),
            ("shepherd-caelum", "shepherd-wise"),
        ] {
            let state = tempfile::tempdir().unwrap();
            let at = "2026-11-19T09:00:00Z";
            recorded_as(name, state.path(), "w1:p7", FAKE_SOCKET, at);
            let herdr =
                FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some(other), None, "w1:p7");
            let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

            let summoned = summon(
                &herdr,
                &shepherd_alive(),
                &*EmbeddedAuthority::at(state.path()).shepherd().of(name),
                Some(&view_pane(&view)),
                Layout::Stacked,
            )
            .unwrap();

            let [split] = herdr.splits().try_into().unwrap();
            assert_eq!(summoned, Summoned::Started(split.pane.clone()));
            assert_eq!(herdr.focused(), vec![split.pane]);
            let [started] = herdr.started().try_into().unwrap();
            assert_eq!(started.name, name);
        }
    }

    #[test]
    fn side_by_side_a_shepherd_starts_left_of_the_view_with_the_view_keeping_two_fifths() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::SideBySide,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(
            (split.from.as_str(), split.side, split.share),
            (view.as_str(), Side::Left, 600)
        );
        assert_eq!(summoned, Summoned::Started(split.pane.clone()));
        assert_eq!(herdr.focused(), vec![split.pane]);
    }

    #[test]
    fn with_no_live_shepherd_it_starts_below_the_view_and_a_second_press_focuses_it() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Split { pane, .. } = &split;
        assert_eq!(
            split,
            Split {
                from: view.clone(),
                pane: pane.clone(),
                side: Side::Below,
                share: 600,
                cwd: "/repo".into(),
                env: vec![("XDG_STATE_HOME".into(), "/state".into())],
            }
        );
        assert_eq!(summoned, Summoned::Started(pane.clone()));
        let [started] = herdr.started().try_into().unwrap();
        assert_eq!(
            (started.name.as_str(), started.pane_id.as_str()),
            ("shepherd", pane.as_str())
        );
        assert!(started.args.is_empty(), "{:?}", started.args);
        let [(_, prompt)] = herdr.prompts().try_into().unwrap();
        assert!(
            prompt.contains("Run `loopherd --skill`, then its Shepherd section, `loopherd --skill --section shepherd`"),
            "{prompt}"
        );
        assert_eq!(herdr.focused(), vec![pane.clone()]);

        let again = summon(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        assert_eq!(again, Summoned::Focused(pane.clone()));
        assert_eq!(herdr.started().len(), 1);
    }

    #[test]
    fn without_a_view_pane_it_starts_nothing() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);

        let summoned = summon(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            None,
            Layout::SideBySide,
        )
        .unwrap();

        assert_eq!(summoned, Summoned::NoPane);
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn a_live_recorded_claude_this_view_cant_focus_starts_nothing_and_keeps_the_handoff() {
        for (record_socket, agent_pane) in
            [("/run/other/herdr.sock", "w1:p7"), (FAKE_SOCKET, "w1:p8")]
        {
            let state = tempfile::tempdir().unwrap();
            recorded_at(state.path(), "w1:p7", record_socket, "2026-11-19T09:00:00Z");
            let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
            let herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, None, agent_pane);
            let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

            let summoned = summon(
                &herdr,
                &shepherd_alive(),
                EmbeddedAuthority::at(state.path()).shepherd(),
                Some(&view_pane(&view)),
                Layout::Stacked,
            )
            .unwrap();

            let Summoned::Elsewhere(place) = summoned else {
                panic!("{record_socket} {agent_pane}: {summoned:?}");
            };
            assert_eq!(
                (place.process.pid, place.socket.to_str()),
                (4242, Some(record_socket))
            );
            assert!(herdr.splits().is_empty() && herdr.started().is_empty());
            assert!(handoff.exists());
            let record = std::fs::read_to_string(state.path().join("shepherd.json")).unwrap();
            assert!(record.contains(r#""used": false"#), "{record}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_handoff_newer_than_the_record_is_resumed_from_once() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");

        let prompt = started_prompt(state.path());

        let moved = state.path().join("handoffs/shepherd/prev.md");
        assert!(prompt.contains("resuming after your handoff"), "{prompt}");
        assert!(prompt.contains(&moved.display().to_string()), "{prompt}");
        let runbook = prompt
            .find("read the shepherd runbook of the repo you run in and of each repo your herds sit in")
            .expect(&prompt);
        let next_steps = prompt.find("the handoff's next steps").expect(&prompt);
        assert!(runbook < next_steps, "{prompt}");
        assert!(prompt.contains("that runbook wins"), "{prompt}");
        assert!(
            prompt.contains(
                "the herd file's `repo =`), where each has one (`docs/agents/shepherd.md`"
            ),
            "{prompt}"
        );
        crate::skill::tests::assert_fallback_chain(&prompt);
        assert!(!handoff.exists() && moved.exists());
        assert!(started_prompt(state.path()).contains("Shepherd section"));
    }

    #[test]
    fn a_handoff_with_no_record_or_older_than_the_record_is_not_resumed_from() {
        let unrecorded = tempfile::tempdir().unwrap();
        handed_off(unrecorded.path(), "2026-11-19T09:05:00Z");
        let stale = tempfile::tempdir().unwrap();
        handed_off(stale.path(), "2026-11-19T08:55:00Z");
        recorded_at(stale.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");

        assert!(started_prompt(unrecorded.path()).contains("Shepherd section"));
        assert!(started_prompt(stale.path()).contains("Shepherd section"));
    }

    #[test]
    fn a_handoff_recorded_on_another_herdr_is_not_resumed_from_or_marked_used() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(
            state.path(),
            "w1:p7",
            "/run/other/herdr.sock",
            "2026-11-19T09:00:00Z",
        );
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");

        assert!(started_prompt(state.path()).contains("Shepherd section"));
        assert!(handoff.exists());
        let record = std::fs::read_to_string(state.path().join("shepherd.json")).unwrap();
        assert!(record.contains(r#""used": false"#), "{record}");
    }

    #[test]
    fn a_handoff_after_the_recorded_claude_moved_to_another_session_is_not_resumed_from() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        handed_off(state.path(), "2026-11-19T09:05:00Z");
        let place = Place {
            pane: "w1:p7".into(),
            socket: FAKE_SOCKET.into(),
            process: Process {
                pid: 4242,
                start: 7,
            },
        };
        let cleared = br#"{"source":"clear","session_id":"s2"}"#;
        EmbeddedAuthority::at(state.path())
            .shepherd()
            .session_started(&place, cleared, &|s| s.into())
            .unwrap();

        assert!(started_prompt(state.path()).contains("Shepherd section"));
    }

    #[test]
    fn the_recorded_pane_whose_claude_has_exited_is_no_live_shepherd() {
        let state = tempfile::tempdir().unwrap();
        recorded(state.path(), "w1:p7", FAKE_SOCKET);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, Some("s9"), "w1:p7");
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);
        let mut restarted = FakeProcs::default();
        restarted.add(4242, "/usr/bin/claude", 1, 8);

        let summoned = summon(
            &herdr,
            &restarted,
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        assert!(matches!(summoned, Summoned::Started(_)), "{summoned:?}");
    }

    /// A herdr whose pane `w1:p1` runs [`PANE_SHELL`], and a record of the
    /// shepherd's Claude (pid 4242) there under that shell.
    fn recorded_under_the_pane_shell(state: &Path, herdr: FakeHerdr) -> (FakeHerdr, String) {
        let pane = herdr
            .create_tab("w1", Path::new("/repo"), "shepherd", &[])
            .unwrap()
            .pane_id;
        assert_eq!(pane, "w1:p1");
        herdr.set_shell_pid(&pane, Some(PANE_SHELL.pid));
        let place = Place {
            pane: pane.clone(),
            socket: FAKE_SOCKET.into(),
            process: Process {
                pid: 4242,
                start: 7,
            },
        };
        let at = humantime::parse_rfc3339("2026-11-19T09:00:00Z").unwrap();
        EmbeddedAuthority::at(state)
            .shepherd()
            .record(&place, Some(PANE_SHELL), "s1", at)
            .unwrap();
        (herdr, pane)
    }

    /// The pane's shell still running, the recorded Claude (pid 4242) gone.
    fn only_the_pane_shell() -> FakeProcs {
        let mut procs = FakeProcs::default();
        procs.add(PANE_SHELL.pid, "/bin/bash", 10, PANE_SHELL.start);
        procs
    }

    #[test]
    fn a_shepherd_claude_restarted_in_its_recorded_pane_is_focused_and_nothing_starts() {
        let state = tempfile::tempdir().unwrap();
        let (herdr, shepherd) = recorded_under_the_pane_shell(
            state.path(),
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, Some("s2"), "w1:p1"),
        );
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &only_the_pane_shell(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        assert_eq!(summoned, Summoned::Focused(shepherd.clone()));
        assert_eq!(herdr.focused(), vec![shepherd]);
        assert!(herdr.splits().is_empty() && herdr.started().is_empty());
    }

    #[test]
    fn the_recorded_shell_left_at_a_bare_prompt_is_no_live_shepherd() {
        let state = tempfile::tempdir().unwrap();
        let (herdr, _) =
            recorded_under_the_pane_shell(state.path(), FakeHerdr::new(&[("w1", "main")]));
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &only_the_pane_shell(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        assert!(matches!(summoned, Summoned::Started(_)), "{summoned:?}");
    }

    #[test]
    fn a_recorded_pane_whose_shell_changed_or_restarted_is_no_live_shepherd() {
        let mut replaced = only_the_pane_shell();
        replaced.add(21, "/bin/bash", 10, 210);
        let mut restarted = FakeProcs::default();
        restarted.add(PANE_SHELL.pid, "/bin/bash", 10, 910);
        for (shell_pid, procs) in [(21, replaced), (PANE_SHELL.pid, restarted)] {
            let state = tempfile::tempdir().unwrap();
            let (herdr, shepherd) = recorded_under_the_pane_shell(
                state.path(),
                FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, Some("s9"), "w1:p1"),
            );
            herdr.set_shell_pid(&shepherd, Some(shell_pid));
            let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

            let summoned = summon(
                &herdr,
                &procs,
                EmbeddedAuthority::at(state.path()).shepherd(),
                Some(&view_pane(&view)),
                Layout::Stacked,
            )
            .unwrap();

            assert!(
                matches!(summoned, Summoned::Started(_)),
                "{shell_pid}: {summoned:?}"
            );
        }
    }

    #[test]
    fn a_recorded_pane_whose_shell_herdr_cant_read_fails_and_starts_nothing() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, Some("s2"), "w1:p1");
        herdr.fail_shell_pid = true;
        let (herdr, _) = recorded_under_the_pane_shell(state.path(), herdr);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let failed = summon(
            &herdr,
            &only_the_pane_shell(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        );

        let error = format!("{:#}", failed.unwrap_err());
        assert!(error.contains("process-info failed"), "{error}");
        assert!(herdr.splits().is_empty() && herdr.started().is_empty());
    }

    #[test]
    fn a_shepherd_still_busy_with_its_prompt_keeps_its_pane() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane.clone()));
        assert!(herdr.has_pane(&split.pane));
        let [started] = herdr.started().try_into().unwrap();
        assert!(started.args.is_empty(), "{:?}", started.args);
        let [(_, prompt)] = herdr.prompts().try_into().unwrap();
        assert!(prompt.contains("Shepherd section"), "{prompt}");
        assert_eq!(
            herdr.agent("shepherd").unwrap().status,
            AgentStatus::Working
        );
    }

    #[test]
    fn a_prompt_whose_enter_a_fresh_claude_swallows_is_submitted_again() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.swallow_enters(1);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane.clone()));
        assert_eq!(herdr.submits(), vec!["shepherd".to_string()]);
        assert_eq!(
            herdr.agent("shepherd").unwrap().status,
            AgentStatus::Working
        );
    }

    #[test]
    fn a_prompt_left_unsubmitted_keeps_the_pane_and_says_to_press_enter() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.swallow_enters(10);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(why.contains("press Enter"), "{why}");
        assert!(herdr.has_pane(&split.pane));
    }

    #[test]
    fn a_dialog_the_prompt_opens_gets_no_enter() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.set_idle_on_prompt();
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);
        herdr.set_screen_on_prompt("w1:p2", "Do you trust this folder?\n❯ 1. Yes\n  2. No\n");

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(why.contains("isn't confirmed submitted"), "{why}");
        assert!(
            why.contains("tell it to run `loopherd --skill` and follow it as the shepherd"),
            "{why}"
        );
        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn a_shepherd_that_finishes_its_prompt_inside_the_wait_is_confirmed_by_done() {
        let state = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.set_done_on_prompt();
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);
        herdr.set_screen_on_prompt("w1:p2", MAIN_VIEW);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane));
        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn a_start_blocked_on_a_dialog_is_focused_and_prompted_once_the_dialog_clears() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedThenIdle;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane.clone()));
        assert_eq!(
            herdr.focused(),
            vec![split.pane.clone(), split.pane.clone()]
        );
        let [(_, prompt)] = herdr.prompts().try_into().unwrap();
        assert!(prompt.contains("Shepherd section"), "{prompt}");
    }

    #[test]
    fn a_start_still_blocked_at_its_timeout_keeps_its_pane_unprompted_and_gives_back_the_handoff() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedForever;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(why.contains("dialog"), "{why}");
        assert!(herdr.has_pane(&split.pane));
        assert_eq!(
            herdr.focused(),
            vec![split.pane.clone(), split.pane.clone()]
        );
        assert!(herdr.prompts().is_empty());
        assert!(handoff.exists());
        let resume = format!(
            "`continue as the loopherd shepherd from {}`",
            handoff.display()
        );
        assert!(why.contains(&resume), "{why}");
        assert!(!why.contains("loopherd --skill"), "{why}");
    }

    #[test]
    fn a_blocked_start_whose_enter_a_fresh_claude_swallows_is_submitted_again() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedThenIdle;
        herdr.swallow_enters(1);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane.clone()));
        assert_eq!(herdr.submits(), vec!["shepherd".to_string()]);
        assert_eq!(
            herdr.agent("shepherd").unwrap().status,
            AgentStatus::Working
        );
    }

    #[test]
    fn a_prompt_refused_after_a_dialog_keeps_the_pane_unprompted() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedThenIdle;
        herdr.fail_prompt = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(why.contains("prompt refused"), "{why}");
        assert!(
            why.contains("to run `loopherd --skill` and follow it as the shepherd"),
            "{why}"
        );
        assert!(herdr.has_pane(&split.pane));
    }

    #[test]
    fn a_prompt_delivered_after_a_dialog_before_its_call_failed_keeps_the_handoff_used() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedThenIdle;
        herdr.fail_prompt_after_delivery = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane));
        assert!(!handoff.exists());
    }

    #[test]
    fn a_shepherd_gone_after_a_dialog_and_a_failed_prompt_closes_its_pane_and_gives_back_the_handoff()
     {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedThenIdle;
        herdr.exit_on_prompt = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let failed = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap_err();

        assert!(format!("{failed:#}").contains("gone"), "{failed:#}");
        let [split] = herdr.splits().try_into().unwrap();
        assert!(!herdr.has_pane(&split.pane));
        assert!(handoff.exists());
    }

    #[test]
    fn a_shepherd_that_exits_from_its_dialog_closes_its_pane_and_gives_back_the_handoff() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::BlockedThenExits;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let failed = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap_err();

        assert!(format!("{failed:#}").contains("gone"), "{failed:#}");
        let [split] = herdr.splits().try_into().unwrap();
        assert!(!herdr.has_pane(&split.pane));
        assert!(handoff.exists());
    }

    #[test]
    fn a_dialog_after_a_failed_prompt_keeps_the_handoff_used_and_says_where_it_went() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt_after_delivery = true;
        herdr.prompt_opens_dialog = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(!handoff.exists());
        let read = state.path().join("handoffs/shepherd/prev.md");
        assert!(read.exists());
        assert!(why.contains("prompt timed out"), "{why}");
        assert!(why.contains("dialog"), "{why}");
        assert!(why.contains("so the handoff stays used"), "{why}");
        let resume = format!(
            "`continue as the loopherd shepherd from {}`",
            read.display()
        );
        assert!(why.contains(&resume), "{why}");
    }

    #[test]
    fn a_dialog_after_a_failed_fresh_start_prompt_says_to_run_the_skill() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt_after_delivery = true;
        herdr.prompt_opens_dialog = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let Summoned::Unprompted(_, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert!(why.contains("dialog"), "{why}");
        assert!(!why.contains("handoff"), "{why}");
        assert!(
            why.contains("to run `loopherd --skill` and follow it as the shepherd"),
            "{why}"
        );
    }

    #[test]
    fn a_prompt_herdr_refuses_as_blocked_by_a_dialog_gives_back_the_handoff() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.dialog_before_prompt = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(why.contains("blocked"), "{why}");
        assert!(herdr.has_pane(&split.pane));
        assert!(handoff.exists());
    }

    #[test]
    fn a_start_that_times_out_closes_its_pane_and_gives_back_the_handoff() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::Hangs;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let failed = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        );

        assert!(failed.is_err());
        let [split] = herdr.splits().try_into().unwrap();
        assert!(!herdr.has_pane(&split.pane));
        assert!(handoff.exists());
    }

    #[test]
    fn a_refused_prompt_keeps_the_pane_unprompted_and_gives_back_the_handoff() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, split.pane);
        assert!(why.contains("prompt refused"), "{why}");
        assert!(herdr.has_pane(&split.pane));
        assert!(handoff.exists());
        let resume = format!(
            "`continue as the loopherd shepherd from {}`",
            handoff.display()
        );
        assert!(why.contains(&resume), "{why}");
    }

    #[test]
    fn a_prompt_delivered_before_its_call_failed_keeps_the_handoff_used() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt_after_delivery = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane));
        assert!(!handoff.exists());
        assert!(state.path().join("handoffs/shepherd/prev.md").exists());
    }

    #[test]
    fn a_resume_prompt_its_box_doesnt_show_keeps_the_handoff_used_and_names_the_prompt_to_send() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        handed_off(state.path(), "2026-11-19T09:05:00Z");
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.set_idle_on_prompt();
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);
        herdr.set_screen_on_prompt("w1:p2", MAIN_VIEW);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let Summoned::Unprompted(_, why) = summoned else {
            panic!("{summoned:?}");
        };
        let read = state.path().join("handoffs/shepherd/prev.md");
        assert!(read.exists());
        let resume = format!(
            "`continue as the loopherd shepherd from {}`",
            read.display()
        );
        assert!(why.contains("isn't confirmed submitted"), "{why}");
        assert!(why.contains(&resume), "{why}");
        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn a_prompt_typed_but_unsubmitted_before_its_call_failed_is_submitted() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt_after_delivery = true;
        herdr.swallow_enters(1);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane));
        assert_eq!(herdr.submits(), vec!["shepherd"]);
        assert!(!handoff.exists());
    }

    #[test]
    fn a_long_prompt_left_collapsed_in_the_box_after_its_call_failed_keeps_the_handoff_used() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("a-long-state-directory-name".repeat(4));
        recorded_at(&state, "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(&state, "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt_after_delivery = true;
        herdr.swallow_enters(1);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(&state).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [(_, prompt)] = herdr.prompts().try_into().unwrap();
        assert!(prompt.chars().count() > 800, "{}", prompt.len());
        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(summoned, Summoned::Started(split.pane));
        assert_eq!(herdr.submits(), vec!["shepherd"]);
        assert!(!handoff.exists());
        assert!(state.join("handoffs/shepherd/prev.md").exists());
    }

    #[test]
    fn a_refused_prompt_under_a_menu_dialog_is_not_taken_as_delivered() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);
        herdr.set_screen(
            "w1:p2",
            " Trust this folder?\n\n /repo\n\n ❯ No, exit\n   Yes, I trust this folder\n",
        );

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let Summoned::Unprompted(pane, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert_eq!(pane, "w1:p2");
        assert!(why.contains("prompt refused"), "{why}");
        assert!(handoff.exists());
    }

    #[test]
    fn a_refused_prompt_whose_handoff_cant_be_given_back_names_where_it_is() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_prompt = true;
        let blocker = handoff.join("blocker");
        herdr.on_prompt = Some(Box::new(move |_| {
            std::fs::create_dir_all(&blocker).unwrap()
        }));
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let Summoned::Unprompted(_, why) = summoned else {
            panic!("{summoned:?}");
        };
        assert!(why.contains("wasn't given back"), "{why}");
        let prev = state.path().join("handoffs/shepherd/prev.md");
        assert!(prev.exists());
        let resume = format!(
            "`continue as the loopherd shepherd from {}`",
            prev.display()
        );
        assert!(why.contains(&resume), "{why}");
    }

    #[test]
    fn a_shepherd_gone_after_ready_closes_its_pane_and_gives_back_the_handoff() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::ReadyThenExits;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let failed = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap_err();

        assert!(format!("{failed:#}").contains("not found"), "{failed:#}");
        let [split] = herdr.splits().try_into().unwrap();
        assert!(!herdr.has_pane(&split.pane));
        assert!(handoff.exists());
    }

    #[test]
    fn a_failed_start_closes_its_pane_and_leaves_the_handoff_for_the_next_press() {
        let state = tempfile::tempdir().unwrap();
        recorded_at(state.path(), "w1:p7", FAKE_SOCKET, "2026-11-19T09:00:00Z");
        let handoff = handed_off(state.path(), "2026-11-19T09:05:00Z");
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.startup = Startup::Fails;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let failed = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        );

        assert!(failed.is_err());
        let [split] = herdr.splits().try_into().unwrap();
        assert!(!herdr.has_pane(&split.pane));
        assert!(handoff.exists());
        assert!(started_prompt(state.path()).contains("resuming after your handoff"));
    }

    #[test]
    fn side_by_side_a_swap_herdr_refuses_starts_no_shepherd_right_of_the_view() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_swap = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let err = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::SideBySide,
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("swap"), "{err:#}");
        assert!(herdr.splits().is_empty());
        assert!(herdr.started().is_empty());
    }

    #[test]
    fn a_focus_that_fails_after_the_start_keeps_the_running_shepherd() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.fail_focus = true;
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let summoned = summon(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::Stacked,
        )
        .unwrap();

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(
            summoned,
            Summoned::Unfocused(split.pane.clone(), "focus failed".into())
        );
        assert!(herdr.has_pane(&split.pane));
        assert_eq!(herdr.started().len(), 1);
    }

    /// A herdr whose tab `w1:t1` holds the live, focused shepherd, `w1:p1`,
    /// and a view pane.
    fn shepherd_beside_view() -> (FakeHerdr, String) {
        let herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p1");
        let shepherd = herdr.add_tab("w1", "shepherd", Path::new("/repo"), true);
        assert_eq!(shepherd, "w1:p1");
        let view = herdr.split("w1:t1", Path::new("/repo"));
        herdr.focus(&shepherd).unwrap();
        (herdr, view)
    }

    fn switch(herdr: &FakeHerdr, view: &str, from: Layout) -> Result<Switch> {
        let state = tempfile::tempdir().unwrap();
        switch_layout(
            herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(view)),
            from,
        )
    }

    /// The tabs herdr holds and the tab each pane is in.
    fn tabs_and_panes(herdr: &FakeHerdr, panes: &[&str]) -> (Vec<String>, Vec<String>) {
        let tabs = herdr.tabs().into_iter().map(|t| t.id).collect();
        let panes = panes
            .iter()
            .map(|p| herdr.pane(p).unwrap().tab_id)
            .collect();
        (tabs, panes)
    }

    #[test]
    fn switching_from_side_by_side_docks_the_shepherd_below_the_view_keeping_two_fifths() {
        let (herdr, view) = shepherd_beside_view();

        let switched = switch(&herdr, &view, Layout::SideBySide).unwrap();

        assert_eq!(switched, Switch::Switched(Layout::Stacked));
        let [dock] = herdr.docks().try_into().unwrap();
        assert_eq!(
            dock,
            Dock {
                pane: "w1:p1".into(),
                target: view.clone(),
                tab: "w1:t1".into(),
                side: Side::Below,
                share: 600,
            }
        );
        assert_eq!(
            tabs_and_panes(&herdr, &["w1:p1", &view]),
            (vec!["w1:t1".into()], vec!["w1:t1".into(), "w1:t1".into()])
        );
        assert_eq!(herdr.started().len(), 0);
        assert_eq!(herdr.focused_pane().unwrap(), Some(view));
    }

    #[test]
    fn switching_from_stacked_docks_the_shepherd_left_of_the_view() {
        let (herdr, view) = shepherd_beside_view();

        let switched = switch(&herdr, &view, Layout::Stacked).unwrap();

        assert_eq!(switched, Switch::Switched(Layout::SideBySide));
        let [dock] = herdr.docks().try_into().unwrap();
        assert_eq!((dock.side, dock.share), (Side::Left, 600));
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_move_herdr_leaves_unchanged_names_its_reason_and_where_the_shepherd_is() {
        let (mut herdr, view) = shepherd_beside_view();
        herdr.unmoved = Some((1, "zoomed_tab".into()));

        let err = switch(&herdr, &view, Layout::SideBySide).unwrap_err();

        let err = format!("{err:#}");
        assert!(err.contains("w1:p1 out to a tab of its own"), "{err}");
        assert!(err.contains("(zoomed_tab; unzoom the tab"), "{err}");
        assert!(
            err.ends_with("the shepherd is still in the view's tab"),
            "{err}"
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert_eq!(herdr.focused_pane().unwrap().as_deref(), Some("w1:p1"));
    }

    #[test]
    fn a_move_back_that_fails_says_which_tab_the_shepherd_is_left_alone_in() {
        let (mut herdr, view) = shepherd_beside_view();
        herdr.unmoved = Some((2, "not_found".into()));

        let err = switch(&herdr, &view, Layout::SideBySide).unwrap_err();

        let err = format!("{err:#}");
        let (tabs, panes) = tabs_and_panes(&herdr, &["w1:p1", &view]);
        let [_, stranded] = tabs.try_into().unwrap();
        assert_eq!(panes, vec![stranded.clone(), "w1:t1".into()]);
        let label = herdr.tabs()[1].label.clone();
        assert!(err.contains("back beside"), "{err}");
        assert!(err.contains("(not_found)"), "{err}");
        assert!(
            err.ends_with(&format!(
                "the shepherd is left alone in tab {label}; s focuses it"
            )),
            "{err}"
        );
        assert_eq!(herdr.focused_pane().unwrap(), Some(view));
    }

    #[test]
    fn a_failed_swap_says_the_shepherd_is_left_on_the_far_side_and_v_retries() {
        let (mut herdr, view) = shepherd_beside_view();
        herdr.fail_swap = true;

        let err = switch(&herdr, &view, Layout::Stacked).unwrap_err();

        let err = format!("{err:#}");
        assert!(err.contains("swap w1:p1 to the Left"), "{err}");
        assert!(
            err.ends_with("the shepherd is left right of the view; press v to try again"),
            "{err}"
        );
        assert_eq!(
            tabs_and_panes(&herdr, &["w1:p1", &view]),
            (vec!["w1:t1".into()], vec!["w1:t1".into(), "w1:t1".into()])
        );
        assert_eq!(herdr.focused_pane().unwrap(), Some(view));
    }

    #[test]
    fn the_recorded_shepherd_switches_without_a_herdr_name_as_s_finds_it() {
        let state = tempfile::tempdir().unwrap();
        recorded(state.path(), "w1:p1", FAKE_SOCKET);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, None, "w1:p1");
        herdr.add_tab("w1", "shepherd", Path::new("/repo"), true);
        let view = herdr.split("w1:t1", Path::new("/repo"));

        let switched = switch_layout(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::SideBySide,
        )
        .unwrap();

        assert_eq!(switched, Switch::Switched(Layout::Stacked));
        assert_eq!(herdr.docks()[0].pane, "w1:p1");
    }

    #[test]
    fn a_recorded_pane_herdr_names_another_shepherds_isnt_switched() {
        let state = tempfile::tempdir().unwrap();
        recorded(state.path(), "w1:p1", FAKE_SOCKET);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(
            Some("shepherd-caelum"),
            None,
            "w1:p1",
        );
        herdr.add_tab("w1", "shepherd", Path::new("/repo"), true);
        let view = herdr.split("w1:t1", Path::new("/repo"));

        let switched = switch_layout(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::SideBySide,
        )
        .unwrap();

        assert_eq!(
            switched,
            Switch::Unswitched("no live shepherd to switch the layout with".into())
        );
        assert!(herdr.docks().is_empty());
    }

    #[test]
    fn a_recorded_shepherd_in_another_herdr_switches_nothing_and_says_so() {
        let state = tempfile::tempdir().unwrap();
        recorded(state.path(), "w9:p1", "/run/other/herdr.sock");
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

        let switched = switch_layout(
            &herdr,
            &shepherd_alive(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            Some(&view_pane(&view)),
            Layout::SideBySide,
        )
        .unwrap();

        assert_eq!(
            switched,
            Switch::Unswitched("the shepherd runs in pane w9:p1 of another herdr".into())
        );
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn with_no_shepherd_pane_in_the_views_tab_nothing_moves_and_it_says_why() {
        let elsewhere =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p1");
        elsewhere.add_tab("w1", "shepherd", Path::new("/repo"), true);
        let none = FakeHerdr::new(&[("w1", "main")]);
        for (herdr, says) in [
            (
                &elsewhere,
                "the shepherd's pane w1:p1 isn't in the view's tab",
            ),
            (&none, "no live shepherd"),
        ] {
            let view = herdr.add_tab("w1", "view", Path::new("/repo"), true);

            let switched = switch(herdr, &view, Layout::SideBySide).unwrap();

            let Switch::Unswitched(why) = switched else {
                panic!("{switched:?}");
            };
            assert!(why.contains(says), "{why}");
            assert_eq!(herdr.mutations(), 0);
        }
    }

    #[test]
    fn a_view_with_no_pane_of_its_own_switches_nothing() {
        let herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p1");
        let state = tempfile::tempdir().unwrap();

        let switched = switch_layout(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            None,
            Layout::SideBySide,
        )
        .unwrap();

        let Switch::Unswitched(why) = switched else {
            panic!("{switched:?}");
        };
        assert!(why.contains("popup"), "{why}");
        assert_eq!(herdr.mutations(), 0);
    }

    /// A herdr with the `shepherd` agent in w9:p9 and a grill in w1:p2,
    /// the human looking at `focused`.
    fn grill_beside_shepherd(focused: &str) -> FakeHerdr {
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(Some("grill"), None, "w1:p2")
            .with_live_agent(Some("other"), None, "w1:p3")
            .with_agent(SHEPHERD);
        herdr.focus(focused).unwrap();
        herdr
    }

    #[test]
    fn hand_back_from_the_focused_pane_focuses_the_live_shepherd() {
        let state = tempfile::tempdir().unwrap();
        let herdr = grill_beside_shepherd("w1:p2");

        let handback = hand_back(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            "w1:p2",
        );

        assert_eq!(handback, Handback::Focused("w9:p9".into()));
        assert_eq!(herdr.focused(), ["w1:p2", "w9:p9"]);
        assert_eq!(handback.to_string(), "focused the shepherd's pane w9:p9");
    }

    #[test]
    fn hand_back_while_the_human_is_in_another_pane_leaves_focus_alone() {
        let state = tempfile::tempdir().unwrap();
        let herdr = grill_beside_shepherd("w1:p3");

        let handback = hand_back(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            "w1:p2",
        );

        assert_eq!(handback, Handback::LeftAlone("w1:p2".into()));
        assert_eq!(herdr.focused(), ["w1:p3"]);
        assert_eq!(
            handback.to_string(),
            "left focus alone: the human is no longer in pane w1:p2"
        );
    }

    #[test]
    fn hand_back_with_no_shepherd_to_focus_changes_nothing_and_says_why() {
        let gone = FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("grill"), None, "w1:p2");
        let mut failing = grill_beside_shepherd("w1:p2");
        failing.fail_focus_of = Some("w9:p9".into());
        let elsewhere = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(Some("grill"), None, "w1:p2")
            .with_live_agent(None, None, "w1:p7");
        let cases = [
            (gone, None, "no live shepherd"),
            (failing, None, "focus w9:p9: focus failed"),
            (
                elsewhere,
                Some("/run/other/herdr.sock"),
                "the shepherd runs outside this herdr, in pane w1:p7",
            ),
        ];
        for (herdr, record_socket, why) in cases {
            let state = tempfile::tempdir().unwrap();
            if let Some(socket) = record_socket {
                recorded(state.path(), "w1:p7", socket);
            }
            herdr.focus("w1:p2").unwrap();

            let handback = hand_back(
                &herdr,
                &shepherd_alive(),
                EmbeddedAuthority::at(state.path()).shepherd(),
                "w1:p2",
            );

            assert_eq!(handback, Handback::Unfocused(why.into()), "{why}");
            assert!(herdr.focused().iter().all(|p| p == "w1:p2"), "{why}");
            assert_eq!(
                handback.to_string(),
                format!("focused no shepherd: {why}; the human switches back themselves")
            );
        }
    }

    #[test]
    fn hand_back_that_cant_read_the_focused_pane_focuses_nothing() {
        let state = tempfile::tempdir().unwrap();
        let herdr = grill_beside_shepherd("w1:p2");
        herdr.set_unreachable(true);

        let handback = hand_back(
            &herdr,
            &FakeProcs::default(),
            EmbeddedAuthority::at(state.path()).shepherd(),
            "w1:p2",
        );

        let Handback::Unfocused(why) = handback else {
            panic!("{handback:?}");
        };
        assert!(why.starts_with("read the focused pane:"), "{why}");
        assert_eq!(herdr.focused(), ["w1:p2"]);
    }
}
