//! `loopherd prompt`: send a ledger entry's stored prompt that spawn couldn't.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::herdr::{AgentBlocked, AgentNotReady, AgentStatus, Herdr, WaitOutcome};
use crate::ledger::Ledger;
use crate::sandbox::Guard;
use crate::subagent_view::{
    TEXT_REACHES_SUBAGENT, ensure_main_view, input_box_empty, input_box_holds, prompt_echoed,
};

/// Enters pressed after a prompt's own before giving up on it.
const RESUBMITS: usize = 3;
/// How long a submission has to show the agent took it.
const TAKEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Makes sure `text`, just sent to `name` in `pane`, was submitted: the
/// agent went to work on it, or finished it when `not_idle_before` is false, or
/// its input box is empty, once seen holding it or under Claude's echo of it.
/// `not_idle_before` is whether `name` wasn't read `idle` before the prompt,
/// so a `done` then may be its last turn's rather than the prompt's.
/// herdr writes the paste and its Enter together, and a Claude that has only
/// just started can take that Enter as part of the paste, so Enter is pressed
/// again a few times, but only while the box visibly holds `text`: an Enter
/// into a dialog would pick its default option.
pub fn ensure_submitted(
    herdr: &dyn Herdr,
    name: &str,
    pane: &str,
    text: &str,
    not_idle_before: bool,
) -> Result<()> {
    let mut seen_holding = false;
    let mut enters = 0;
    for check in 0..=RESUBMITS {
        if started(herdr, name, not_idle_before)? {
            return Ok(());
        }
        let screen = herdr
            .visible_text(pane)
            .with_context(|| format!("read {name}'s pane {pane} for its prompt"))?;
        if input_box_holds(&screen, text) {
            seen_holding = true;
            if check == RESUBMITS {
                return Err(unsubmitted(name, pane, Some(enters)));
            }
            herdr
                .submit(name)
                .with_context(|| format!("press Enter to submit {name}'s prompt"))?;
            enters += 1;
        } else if input_box_empty(&screen) && (seen_holding || prompt_echoed(&screen, text)) {
            return Ok(());
        }
    }
    Err(unsubmitted(name, pane, None))
}

fn unsubmitted(name: &str, pane: &str, enters_in_box: Option<usize>) -> anyhow::Error {
    Unsubmitted {
        name: name.to_string(),
        pane: pane.to_string(),
        enters_in_box,
    }
    .into()
}

/// [`ensure_submitted`]'s error when the check ran but didn't confirm the
/// prompt, as against herdr failing during it.
#[derive(Debug)]
pub struct Unsubmitted {
    name: String,
    pane: String,
    /// The Enters pressed, when the box still holds the prompt; `None` when
    /// the box doesn't show it, so no more Enters were pressed.
    enters_in_box: Option<usize>,
}

impl Unsubmitted {
    /// Whether the input box still shows the prompt, so Enter there sends it.
    pub fn in_box(&self) -> bool {
        self.enters_in_box.is_some()
    }
}

impl std::fmt::Display for Unsubmitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Unsubmitted { name, pane, .. } = self;
        match self.enters_in_box {
            Some(enters) => write!(
                f,
                "{name}'s prompt is still unsubmitted in its input box after {enters} more \
                 Enter{}: press Enter in pane {pane}",
                if enters == 1 { "" } else { "s" }
            ),
            None => write!(
                f,
                "{name}'s prompt isn't confirmed submitted, and its input box doesn't show the \
                 prompt to press Enter on: check pane {pane}"
            ),
        }
    }
}

impl std::error::Error for Unsubmitted {}

/// How `text`, whose `herdr agent prompt` call failed, fared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// herdr refused the agent as blocked or not yet running, so typed
    /// nothing, or nothing shows the text arrived.
    Missed,
    /// The agent went to work, or the text sits in its input box.
    Seen,
    /// The agent is blocked, or can't be read, once the wait for it to react
    /// ends. That is taken as a dialog the text raised, but one of the
    /// agent's own would look the same.
    JudgedFromBlock,
}

/// Whether `text`, whose `herdr agent prompt` call failed with `error`,
/// reached `name` anyway: a failed call doesn't prove nothing was typed.
pub fn delivered(
    herdr: &dyn Herdr,
    name: &str,
    pane: &str,
    text: &str,
    error: &anyhow::Error,
) -> Delivery {
    if error.is::<AgentBlocked>() || error.is::<AgentNotReady>() {
        return Delivery::Missed;
    }
    let worked = herdr.wait(
        name,
        &[
            AgentStatus::Working,
            AgentStatus::Done,
            AgentStatus::Blocked,
        ],
        TAKEN_TIMEOUT,
    );
    if matches!(worked, Ok(WaitOutcome::Reached)) {
        // herdr refuses a blocked agent, so a block now is taken as raised by the text.
        let blocked = herdr
            .agent(name)
            .map_or(true, |agent| agent.status == AgentStatus::Blocked);
        return if blocked {
            Delivery::JudgedFromBlock
        } else {
            Delivery::Seen
        };
    }
    if herdr
        .visible_text(pane)
        .is_ok_and(|screen| input_box_holds(&screen, text))
    {
        Delivery::Seen
    } else {
        Delivery::Missed
    }
}

fn started(herdr: &dyn Herdr, name: &str, not_idle_before: bool) -> Result<bool> {
    let started: &[AgentStatus] = if not_idle_before {
        &[AgentStatus::Working, AgentStatus::Blocked]
    } else {
        &[
            AgentStatus::Working,
            AgentStatus::Blocked,
            AgentStatus::Done,
        ]
    };
    let outcome = herdr
        .wait(name, started, TAKEN_TIMEOUT)
        .with_context(|| format!("wait for {name} to take its prompt"))?;
    Ok(outcome == WaitOutcome::Reached)
}

/// Sends `name`'s stored prompt to its live agent and marks it sent,
/// refusing a pane that shows a subagent's view, and any member outside the
/// herd of the lead `guard` says runs this loopherd.
pub fn prompt(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    name: &str,
    force: bool,
    guard: &Guard,
) -> Result<()> {
    let record = ledger
        .entries()?
        .remove(name)
        .ok_or_else(|| anyhow!("{name} is not in the ledger"))?;
    if let Some(why) = guard.caller_refusal(&record)? {
        bail!("refused: {why}");
    }
    if record.prompt_sent && !force {
        bail!("{name}'s prompt was already sent; pass --force to send it again");
    }
    let text = record
        .prompt
        .clone()
        .ok_or_else(|| anyhow!("{name} has no stored prompt"))?;
    let agent = herdr
        .agents()?
        .into_iter()
        .find(|a| a.name.as_deref() == Some(name))
        .ok_or_else(|| anyhow!("no live agent is named {name}"))?;
    if agent.status == AgentStatus::Blocked {
        bail!(
            "{name} is blocked: answer it in pane {}, then run loopherd prompt {name} again",
            agent.pane_id
        );
    }
    ensure_main_view(
        herdr,
        name,
        &agent.pane_id,
        TEXT_REACHES_SUBAGENT,
        &format!("run loopherd prompt {name} again"),
    )?;
    herdr.prompt(name, &text)?;
    ledger.update(name, &mut |record| {
        record.prompt_sent = true;
        Ok(())
    })?;
    let not_idle_before = agent.status != AgentStatus::Idle;
    ensure_submitted(herdr, name, &agent.pane_id, &text, not_idle_before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herd::Paths;
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::{AgentRecord, MemLedger};
    use crate::subagent_view::screens::{MAIN_VIEW, SUBAGENT_PICKER, SUBAGENT_PROMPT};

    #[test]
    fn a_prompt_herdr_typed_nothing_for_is_not_delivered_though_a_dialog_shows_after() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("lh-1", AgentStatus::Blocked);
        for refusal in [
            anyhow::Error::new(AgentBlocked),
            anyhow::Error::new(AgentNotReady),
        ] {
            assert_eq!(
                delivered(&herdr, "lh-1", "w9:p9", "go", &refusal),
                Delivery::Missed,
                "{refusal}"
            );
        }
    }

    #[test]
    fn a_dialog_after_any_other_failed_prompt_is_judged_delivered() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("lh-1", AgentStatus::Blocked);

        assert_eq!(
            delivered(&herdr, "lh-1", "w9:p9", "go", &anyhow!("prompt timed out")),
            Delivery::JudgedFromBlock
        );
    }

    #[test]
    fn an_agent_at_work_after_a_failed_prompt_is_seen_delivered() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("lh-1", AgentStatus::Working);

        assert_eq!(
            delivered(&herdr, "lh-1", "w9:p9", "go", &anyhow!("prompt timed out")),
            Delivery::Seen
        );
    }

    #[test]
    fn an_agent_at_work_that_blocks_after_the_wait_is_judged_from_its_block() {
        let mut herdr = FakeHerdr::new(&[]).with_agent_in("lh-1", AgentStatus::Working);
        herdr.dialog_after_wait = true;

        assert_eq!(
            delivered(&herdr, "lh-1", "w9:p9", "go", &anyhow!("prompt timed out")),
            Delivery::JudgedFromBlock
        );
    }

    #[test]
    fn an_agent_at_work_that_cant_be_read_after_the_wait_is_judged_from_a_block() {
        let mut herdr = FakeHerdr::new(&[]).with_agent_in("lh-1", AgentStatus::Working);
        herdr.fail_agent_get = true;

        assert_eq!(
            delivered(&herdr, "lh-1", "w9:p9", "go", &anyhow!("prompt timed out")),
            Delivery::JudgedFromBlock
        );
    }

    fn record(name: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w9:p9".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: None,
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w9".into(),
            workspace_label: Some("loopherd".into()),
            claude_args: vec![],
            prompt: Some("start work".into()),
            prompt_sent: false,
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

    fn ledger_with(record: AgentRecord) -> MemLedger {
        MemLedger([(record.name.clone(), record)].into(), vec![])
    }

    fn no_lead() -> Guard {
        Guard::new(Paths::under(std::path::Path::new("/nonexistent")), None)
    }

    /// The guard of lead `lead` of herd `herd` running this loopherd, kept under `root`.
    fn lead_of(root: &std::path::Path, lead: &str, herd: &str) -> Guard {
        let paths = Paths::under(root);
        let dir = paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{lead}.lead.json")),
            format!("{{\"herd\": \"{herd}\", \"args\": []}}"),
        )
        .unwrap();
        Guard::new(paths, Some(lead.into()))
    }

    #[test]
    fn a_lead_prompts_a_member_of_its_own_herd() {
        let root = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        let mut ledger = ledger_with(AgentRecord {
            herd: Some("h".into()),
            ..record("a")
        });

        prompt(
            &herdr,
            &mut ledger,
            "a",
            false,
            &lead_of(root.path(), "lead-h", "h"),
        )
        .unwrap();

        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_lead_cant_prompt_a_member_of_another_herd() {
        let root = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        let ledger = ledger_with(AgentRecord {
            herd: Some("h".into()),
            ..record("a")
        });
        let before = ledger.0.clone();
        let mut ledger = ledger;

        let err = prompt(
            &herdr,
            &mut ledger,
            "a",
            false,
            &lead_of(root.path(), "lead-o", "o"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "refused: a isn't a member of lead-o's herd, and lead-o runs this loopherd"
        );
        assert_eq!(ledger.0, before);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn sends_the_stored_prompt_and_marks_it_sent() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        let mut ledger = ledger_with(record("a"));
        prompt(&herdr, &mut ledger, "a", false, &no_lead()).unwrap();
        assert_eq!(herdr.prompts(), vec![("a".into(), "start work".into())]);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn a_prompt_left_unsubmitted_is_marked_sent_and_fails_naming_its_pane() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        herdr.swallow_enters(4);
        let mut ledger = ledger_with(record("a"));

        let err = prompt(&herdr, &mut ledger, "a", false, &no_lead()).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "a's prompt is still unsubmitted in its input box after 3 more Enters: \
             press Enter in pane w9:p9"
        );
        assert_eq!(herdr.submits().len(), 3);
        assert!(ledger.0["a"].prompt_sent);
    }

    fn box_showing(line: &str) -> String {
        MAIN_VIEW.replace("❯ \n", &format!("❯ {line}\n"))
    }

    #[test]
    fn a_box_showing_a_paste_marker_gets_enters() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("a", AgentStatus::Idle);
        herdr.set_screen("w9:p9", &box_showing("[Pasted text #1 +40 lines]"));

        let err = ensure_submitted(&herdr, "a", "w9:p9", "start work", false).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "a's prompt is still unsubmitted in its input box after 3 more Enters: \
             press Enter in pane w9:p9"
        );
        assert_eq!(herdr.submits().len(), 3);
    }

    #[test]
    fn a_box_not_showing_the_prompt_gets_no_enter() {
        for screen in [
            box_showing("Try \"fix lint errors\""),
            box_showing("1. Yes"),
            "Do you trust this folder?\n❯ 1. Yes\n  2. No\n".to_string(),
            MAIN_VIEW.to_string(),
        ] {
            let herdr = FakeHerdr::new(&[]).with_agent_in("a", AgentStatus::Idle);
            herdr.set_screen("w9:p9", &screen);

            let err = ensure_submitted(&herdr, "a", "w9:p9", "start work", false).unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                "a's prompt isn't confirmed submitted, and its input box doesn't show the \
                 prompt to press Enter on: check pane w9:p9",
                "{screen}"
            );
            assert!(herdr.submits().is_empty(), "{screen}");
        }
    }

    #[test]
    fn a_paste_dropped_entirely_isnt_taken_for_an_empty_box() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        herdr.set_idle_on_prompt();
        herdr.set_screen("w9:p9", MAIN_VIEW);
        let mut ledger = ledger_with(record("a"));

        let err = prompt(&herdr, &mut ledger, "a", false, &no_lead()).unwrap_err();

        assert!(
            format!("{err:#}").contains("isn't confirmed submitted"),
            "{err:#}"
        );
        assert!(herdr.submits().is_empty());
        assert!(ledger.0["a"].prompt_sent);
    }

    fn echoed_above_an_empty_box(sent: &str) -> String {
        format!("❯ {sent}\n● ok\n\n{MAIN_VIEW}")
    }

    #[test]
    fn a_prompt_echoed_above_an_empty_box_counts_as_taken_though_no_working_was_seen() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        herdr.set_idle_on_prompt();
        herdr.set_screen_on_prompt("w9:p9", &echoed_above_an_empty_box("start work"));
        let mut ledger = ledger_with(record("a"));

        prompt(&herdr, &mut ledger, "a", false, &no_lead()).unwrap();

        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn an_empty_box_under_another_prompt_isnt_taken() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        herdr.set_idle_on_prompt();
        herdr.set_screen_on_prompt("w9:p9", &echoed_above_an_empty_box("an earlier ask"));
        let mut ledger = ledger_with(record("a"));

        let err = prompt(&herdr, &mut ledger, "a", false, &no_lead()).unwrap_err();

        assert!(
            format!("{err:#}").contains("isn't confirmed submitted"),
            "{err:#}"
        );
    }

    #[test]
    fn a_box_emptied_after_holding_the_prompt_counts_as_taken() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        herdr.set_idle_on_prompt();
        herdr.swallow_enters(1);
        let mut ledger = ledger_with(record("a"));

        prompt(&herdr, &mut ledger, "a", false, &no_lead()).unwrap();

        assert_eq!(herdr.submits().len(), 1);
        assert_eq!(herdr.agent("a").unwrap().status, AgentStatus::Idle);
    }

    fn assert_refused(herdr: &FakeHerdr, ledger: MemLedger, name: &str, force: bool, msg: &str) {
        let before = ledger.0.clone();
        let mut ledger = ledger;
        let err = prompt(herdr, &mut ledger, name, force, &no_lead()).unwrap_err();
        assert_eq!(format!("{err:#}"), msg);
        assert_eq!(ledger.0, before);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn an_unknown_name_is_refused() {
        let herdr = FakeHerdr::new(&[]).with_agent("ghost");
        assert_refused(
            &herdr,
            ledger_with(record("a")),
            "ghost",
            false,
            "ghost is not in the ledger",
        );
    }

    #[test]
    fn an_already_sent_prompt_is_refused_without_force() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        let sent = AgentRecord {
            prompt_sent: true,
            ..record("a")
        };
        assert_refused(
            &herdr,
            ledger_with(sent),
            "a",
            false,
            "a's prompt was already sent; pass --force to send it again",
        );
    }

    #[test]
    fn force_sends_an_already_sent_prompt_again() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        let sent = AgentRecord {
            prompt_sent: true,
            ..record("a")
        };
        let mut ledger = ledger_with(sent);
        prompt(&herdr, &mut ledger, "a", true, &no_lead()).unwrap();
        assert_eq!(herdr.prompts(), vec![("a".into(), "start work".into())]);
        assert!(ledger.0["a"].prompt_sent);
    }

    #[test]
    fn force_on_a_done_member_doesnt_take_its_old_done_as_the_prompt_taken() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        herdr.set_status("a", AgentStatus::Done);
        herdr.swallow_enters(4);
        let mut ledger = ledger_with(AgentRecord {
            prompt_sent: true,
            ..record("a")
        });

        let err = prompt(&herdr, &mut ledger, "a", true, &no_lead()).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "a's prompt is still unsubmitted in its input box after 3 more Enters: \
             press Enter in pane w9:p9"
        );
        assert_eq!(herdr.submits().len(), 3);
    }

    #[test]
    fn force_on_an_idle_member_that_finishes_inside_the_wait_takes_its_done_as_the_prompt_taken() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("a", AgentStatus::Idle);
        herdr.set_done_on_prompt();
        herdr.set_screen_on_prompt("w9:p9", &box_showing("Try \"fix lint errors\""));
        let mut ledger = ledger_with(AgentRecord {
            prompt_sent: true,
            ..record("a")
        });

        prompt(&herdr, &mut ledger, "a", true, &no_lead()).unwrap();

        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn force_on_a_done_member_that_finishes_inside_the_wait_falls_to_its_box_and_gets_no_enter() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("a", AgentStatus::Done);
        herdr.set_done_on_prompt();
        herdr.set_screen_on_prompt("w9:p9", &box_showing("Try \"fix lint errors\""));
        let mut ledger = ledger_with(AgentRecord {
            prompt_sent: true,
            ..record("a")
        });

        let err = prompt(&herdr, &mut ledger, "a", true, &no_lead()).unwrap_err();

        assert!(
            format!("{err:#}").contains("isn't confirmed submitted"),
            "{err:#}"
        );
        assert!(herdr.submits().is_empty());
    }

    #[test]
    fn force_on_a_member_not_read_idle_doesnt_take_a_later_done_for_a_prompt_left_in_its_box() {
        for before in [AgentStatus::Working, AgentStatus::Unknown] {
            let herdr = FakeHerdr::new(&[]).with_agent_in("a", before);
            herdr.set_turn_ends_on_prompt();
            herdr.swallow_enters(1);
            let mut ledger = ledger_with(AgentRecord {
                prompt_sent: true,
                ..record("a")
            });

            prompt(&herdr, &mut ledger, "a", true, &no_lead()).unwrap();

            assert_eq!(herdr.submits().len(), 1, "{before:?}");
        }
    }

    #[test]
    fn a_name_with_no_live_agent_is_refused() {
        let herdr = FakeHerdr::new(&[]).with_agent("other");
        assert_refused(
            &herdr,
            ledger_with(record("a")),
            "a",
            false,
            "no live agent is named a",
        );
    }

    #[test]
    fn a_blocked_agent_is_refused_and_its_dialog_left_alone() {
        let herdr = FakeHerdr::new(&[]).with_agent_in("a", AgentStatus::Blocked);
        assert_refused(
            &herdr,
            ledger_with(record("a")),
            "a",
            true,
            "a is blocked: answer it in pane w9:p9, then run loopherd prompt a again",
        );
        assert_eq!(herdr.agent("a").unwrap().status, AgentStatus::Blocked);
    }

    #[test]
    fn an_entry_without_a_stored_prompt_is_refused() {
        let herdr = FakeHerdr::new(&[]).with_agent("a");
        let none = AgentRecord {
            prompt: None,
            ..record("a")
        };
        assert_refused(
            &herdr,
            ledger_with(none),
            "a",
            false,
            "a has no stored prompt",
        );
    }

    #[test]
    fn a_pane_showing_a_subagent_view_is_refused_even_with_force() {
        for screen in [SUBAGENT_PROMPT, SUBAGENT_PICKER] {
            let herdr = FakeHerdr::new(&[]).with_agent("a");
            herdr.set_screen("w9:p9", screen);
            assert_refused(
                &herdr,
                ledger_with(record("a")),
                "a",
                true,
                "a's pane w9:p9 is showing a subagent's view, so text sent there would reach the \
                 subagent: switch the pane back to the main conversation, then run loopherd prompt a again",
            );
        }
    }
}
