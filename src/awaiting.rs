//! A member's question, or a lead's gate request, waits for the next prompt in its pane.
//! An `awaiting-<pane>` mark in the mailboxes store names the member, so
//! a prompt in an unmarked pane costs one file check.

use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use crate::ledger::{Ledger, Process};
use crate::report::{Body, Entry, Held, Kind, Mailboxes};

/// What a member has waited on since its last `answered` or `start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    /// `Question` when any question waits, else `Gate`.
    pub kind: Kind,
    /// When the oldest entry of that kind was filed, as its entry says.
    pub at: String,
    pub since: SystemTime,
    pub text: String,
    /// How many more of that kind wait.
    pub more: usize,
}

/// Marks `pane` as the lead `lead` waiting for an answer there.
pub fn mark(mailboxes: &dyn Mailboxes, pane: &str, lead: &str) -> Result<()> {
    hold(mailboxes, pane)?.write(lead)
}

/// Marks the own pane of `name`, which just filed `kind`, when its report
/// waits for an answer: any member's question, or a lead's gate request.
pub fn filed(ledger: &dyn Ledger, mailboxes: &dyn Mailboxes, name: &str, kind: Kind) -> Result<()> {
    if !matches!(kind, Kind::Question | Kind::Gate) {
        return Ok(());
    }
    let record = ledger
        .entries()?
        .remove(name)
        .filter(|r| !r.retired)
        .with_context(|| format!("{name} has no unretired record in the ledger"))?;
    if kind == Kind::Gate && !record.is_lead() {
        return Ok(());
    }
    // The prompt hook looks under `$HERDR_PANE_ID`, which a move to another workspace doesn't change.
    let own_pane = record.env_pane_id.as_deref().unwrap_or(&record.pane_id);
    mark(mailboxes, own_pane, name)
}

/// Answers the member marked on `pane` for the prompt in a UserPromptSubmit
/// hook's `input`, unless that prompt is a finished background task's or
/// subagent's, or comes from a pane that isn't the lead's own per the ledger,
/// as a reused pane id's or another machine's.
pub fn prompted(
    ledger: &dyn Ledger,
    mailboxes: &dyn Mailboxes,
    pane: &str,
    lineage: &[Process],
    input: &[u8],
    now: SystemTime,
) -> Result<()> {
    if !mailboxes.marks().exists("", &kind(pane)) {
        return Ok(());
    }
    let input: Option<serde_json::Value> = serde_json::from_slice(input).ok();
    let prompt = input.as_ref().and_then(|i| i["prompt"].as_str());
    if prompt.is_some_and(crate::pane_label::is_background_event) {
        return Ok(());
    }
    let held = hold(mailboxes, pane)?;
    let Some(lead) = held.read()? else {
        return Ok(());
    };
    // The lead can write this directory, so its mark mustn't reach another path.
    crate::spawn::validate_name(&lead).with_context(|| format!("the mark on {pane}"))?;
    let own = ledger.entries()?.remove(&lead).is_some_and(|r| {
        !r.retired && r.hosted_elsewhere(ledger.host()).is_none() && r.is_own_pane(pane, lineage)
    });
    if !own {
        return Ok(());
    }
    mailboxes.append(&lead, &Entry::new(now, Body::Answered {}))?;
    held.remove()
}

/// Removes `pane`'s mark when it names `lead`; a warning line if that fails.
pub fn unmark(mailboxes: &dyn Mailboxes, pane: &str, lead: &str) -> Option<String> {
    if !mailboxes.marks().exists("", &kind(pane)) {
        return None;
    }
    unmark_held(mailboxes, pane, lead)
        .err()
        .map(|e| format!("warning: {e:#}"))
}

/// Removes every mark naming `lead`, whose new session waits on nothing;
/// a warning naming any it couldn't remove. Gives up on the rest once
/// [`LOCK_TIMEOUT`] has passed in all, as the lead may hold many.
pub fn started(mailboxes: &dyn Mailboxes, lead: &str) -> Option<String> {
    started_within(mailboxes, lead, LOCK_TIMEOUT)
}

fn started_within(mailboxes: &dyn Mailboxes, lead: &str, budget: Duration) -> Option<String> {
    let panes = match marked_panes(mailboxes, lead) {
        Ok(panes) => panes,
        Err(e) => return Some(format!("{e:#}")),
    };
    let deadline = Instant::now() + budget;
    let mut failed = vec![];
    let mut panes = panes.iter();
    for pane in panes.by_ref() {
        let wait = deadline.saturating_duration_since(Instant::now());
        if let Err(e) = unmark_held_within(mailboxes, pane, lead, wait) {
            failed.push(format!("{e:#}"));
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    // Past the deadline the rest only try the lock, naming no holder.
    let mut still_held = 0;
    for pane in panes {
        match mailboxes.marks().try_hold("", &kind(pane)) {
            Ok(Some(held)) => {
                if let Err(e) = unmark_if_lead(held, lead) {
                    failed.push(format!("{e:#}"));
                }
            }
            Ok(None) => still_held += 1,
            Err(e) => failed.push(format!("{e:#}")),
        }
    }
    if still_held > 0 {
        let budget = humantime::format_duration(budget);
        failed.push(format!(
            "{still_held} more still held once {budget} ran out"
        ));
    }
    (!failed.is_empty()).then(|| failed.join("; "))
}

/// The member's oldest question after its last `answered` or `start`, else its
/// oldest gate request, while a mark lets a prompt answer it: a wait nothing
/// can end isn't shown.
pub fn wait(mailboxes: &dyn Mailboxes, member: &str, lead: bool) -> Option<Wait> {
    let wait = wait_elsewhere(mailboxes, member, lead)?;
    let marked = !marked_panes(mailboxes, member).ok()?.is_empty();
    marked.then_some(wait)
}

/// [`wait`] of a member another machine runs, whose marks stay on that machine:
/// its entries alone tell. A worker's question from a version that never
/// recorded its answer may be long settled, so it isn't one.
pub fn wait_elsewhere(mailboxes: &dyn Mailboxes, member: &str, lead: bool) -> Option<Wait> {
    let (entries, _) = mailboxes.history(member).ok()?;
    // An entry lost to a copy may have been the answer.
    let ends = |e: &Entry| {
        matches!(
            e.body,
            Body::Answered {} | Body::Start { .. } | Body::Missing { .. }
        )
    };
    let after = entries.iter().rposition(ends).map_or(0, |i| i + 1);
    let of = |kind| {
        let reports = entries[after..]
            .iter()
            .filter(|e| lead || e.answerable)
            .filter_map(|e| Some((e, e.report()?)));
        let mut waiting = reports.filter(|(_, (k, _))| *k == kind);
        let (oldest, (_, text)) = waiting.next()?;
        Some(Wait {
            kind,
            at: oldest.when(),
            since: humantime::parse_rfc3339_weak(&oldest.at).ok()?,
            text: text.to_string(),
            more: waiting.count(),
        })
    };
    of(Kind::Question).or_else(|| of(Kind::Gate))
}

fn unmark_held(mailboxes: &dyn Mailboxes, pane: &str, lead: &str) -> Result<()> {
    unmark_held_within(mailboxes, pane, lead, LOCK_TIMEOUT)
}

fn unmark_held_within(
    mailboxes: &dyn Mailboxes,
    pane: &str,
    lead: &str,
    wait: Duration,
) -> Result<()> {
    unmark_if_lead(mailboxes.marks().hold("", &kind(pane), wait)?, lead)
}

fn unmark_if_lead(held: Held, lead: &str) -> Result<()> {
    match held.read()? {
        Some(marked) if marked == lead => held.remove(),
        _ => Ok(()),
    }
}

/// The panes whose marks name `lead`, skipping marks that can't be read, as
/// junk the lead wrote into this directory.
fn marked_panes(mailboxes: &dyn Mailboxes, lead: &str) -> Result<Vec<String>> {
    let marks = mailboxes.marks();
    let mut panes = marks.named(AWAITING)?;
    // Staged marks, left by a writer killed before it renamed them into place.
    panes.retain(|pane| !pane.ends_with(".staged"));
    panes.retain(|pane| marks.read("", &kind(pane)).ok().flatten().as_deref() == Some(lead));
    panes.sort();
    Ok(panes)
}

const AWAITING: &str = "awaiting-";

fn kind(pane: &str) -> String {
    format!("{AWAITING}{pane}")
}

/// The lead can write this directory, so a lock it holds must not stall its broker for long.
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

fn hold(mailboxes: &dyn Mailboxes, pane: &str) -> Result<Held> {
    mailboxes.marks().hold("", &kind(pane), LOCK_TIMEOUT)
}

#[cfg(test)]
mod portable_tests {
    use std::path::Path;

    use super::*;
    use crate::ledger::{AgentRecord, MemLedger, Role};
    use crate::report::FileMailboxes;

    fn lead(name: &str, pane: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: pane.into(),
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
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: Some("prs".into()),
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role: Some(Role::Lead),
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

    fn at(s: &str) -> SystemTime {
        humantime::parse_rfc3339(s).unwrap()
    }

    fn ask(dir: &Path) {
        let question = Body::report(Kind::Question, "which DB?");
        FileMailboxes::at(dir)
            .append("lead-h", &Entry::new(at("2026-11-24T10:00:00Z"), question))
            .unwrap();
    }

    fn waits(dir: &Path) -> bool {
        wait(&FileMailboxes::at(dir), "lead-h", true).is_some()
    }

    fn answer(dir: &Path, pane: &str) {
        let ledger = MemLedger(
            [("lead-h".to_string(), lead("lead-h", pane))].into(),
            vec![],
        );
        prompted(
            &ledger,
            &FileMailboxes::at(dir),
            pane,
            &[],
            br#"{"prompt":"postgres"}"#,
            at("2026-11-24T10:30:00Z"),
        )
        .unwrap();
        let (entries, _) = FileMailboxes::at(dir).history("lead-h").unwrap();
        assert_eq!(
            entries.last(),
            Some(&Entry::new(at("2026-11-24T10:30:00Z"), Body::Answered {}))
        );
    }

    #[test]
    fn a_question_waits_in_a_pane_whose_id_holds_a_colon_until_a_prompt_answers_it() {
        let dir = tempfile::tempdir().unwrap();
        ask(dir.path());
        mark(&FileMailboxes::at(dir.path()), "w2:p8", "lead-h").unwrap();
        assert!(waits(dir.path()));

        answer(dir.path(), "w2:p8");

        assert!(!waits(dir.path()));
        assert!(
            marked_panes(&FileMailboxes::at(dir.path()), "lead-h")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_wait_marked_by_an_earlier_version_shows_until_a_prompt_answers_it() {
        let dir = tempfile::tempdir().unwrap();
        ask(dir.path());
        std::fs::write(dir.path().join(".awaiting-w2:p8"), "lead-h").unwrap();
        assert!(waits(dir.path()));

        answer(dir.path(), "w2:p8");

        assert!(
            marked_panes(&FileMailboxes::at(dir.path()), "lead-h")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_start_clears_a_mark_an_earlier_version_left() {
        let dir = tempfile::tempdir().unwrap();
        ask(dir.path());
        std::fs::write(dir.path().join(".awaiting-w2:p8"), "lead-h").unwrap();

        assert_eq!(started(&FileMailboxes::at(dir.path()), "lead-h"), None);

        assert!(!waits(dir.path()));
        assert!(!dir.path().join(".awaiting-w2:p8").exists());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::ledger::{AgentRecord, MemLedger, Role};
    use crate::report::{Body, Entry};

    fn mark_path(dir: &Path, pane: &str) -> PathBuf {
        dir.join(format!(".awaiting-{pane}"))
    }

    fn lock(dir: &Path, pane: &str) -> Result<Held> {
        hold(&FileMailboxes::at(dir), pane)
    }

    fn lead(name: &str, pane: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: pane.into(),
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
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: Some("prs".into()),
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role: Some(Role::Lead),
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

    fn ledger_of(records: Vec<AgentRecord>) -> MemLedger {
        MemLedger(
            records.into_iter().map(|r| (r.name.clone(), r)).collect(),
            vec![],
        )
    }

    fn at(s: &str) -> SystemTime {
        humantime::parse_rfc3339(s).unwrap()
    }

    fn file(dir: &Path, kind: Kind, text: &str, when: &str) {
        FileMailboxes::at(dir)
            .append("lead-h", &Entry::new(at(when), Body::report(kind, text)))
            .unwrap();
        mark(&FileMailboxes::at(dir), "p-lead", "lead-h").unwrap();
    }

    fn prompt(dir: &Path, text: &str, when: &str) {
        prompt_in(
            &ledger_of(vec![lead("lead-h", "p-lead")]),
            dir,
            "p-lead",
            text,
            when,
        );
    }

    fn prompt_in(ledger: &MemLedger, dir: &Path, pane: &str, text: &str, when: &str) {
        let input = serde_json::json!({ "prompt": text }).to_string();
        prompted(
            ledger,
            &FileMailboxes::at(dir),
            pane,
            &[],
            input.as_bytes(),
            at(when),
        )
        .unwrap();
    }

    const NOTIFICATION: &str = "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n</task-notification>";

    #[test]
    fn a_gate_request_waits_until_a_prompt_in_the_lead_s_pane_answers_it() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9 at abc123",
            "2026-11-24T23:22:00Z",
        );

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true),
            Some(Wait {
                kind: Kind::Gate,
                at: "2026-11-24 23:22".into(),
                since: at("2026-11-24T23:22:00Z"),
                text: "Gate request: #9 at abc123".into(),
                more: 0,
            })
        );

        prompt(dir.path(), "gate #9 passed", "2026-11-24T23:40:00Z");

        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);
        let (entries, _) = FileMailboxes::at(dir.path()).history("lead-h").unwrap();
        assert_eq!(
            entries.last(),
            Some(&Entry::new(at("2026-11-24T23:40:00Z"), Body::Answered {}))
        );
    }

    #[test]
    fn a_prompt_in_a_pane_marked_for_a_lead_hosted_elsewhere_leaves_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T23:22:00Z",
        );
        let mut away = lead("lead-h", "p-lead");
        away.host = Some("laptop".into());

        prompt_in(
            &ledger_of(vec![away]),
            dir.path(),
            "p-lead",
            "gate #9 passed",
            "2026-11-24T23:40:00Z",
        );

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true).map(|w| w.kind),
            Some(Kind::Gate)
        );
    }

    #[test]
    fn a_prompt_that_is_one_task_notification_leaves_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T23:22:00Z",
        );

        prompt(dir.path(), NOTIFICATION, "2026-11-24T23:40:00Z");

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true).map(|w| w.kind),
            Some(Kind::Gate)
        );
        prompt(dir.path(), "go on", "2026-11-24T23:41:00Z");
        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);
    }

    #[test]
    fn one_prompt_answers_every_question_waiting() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Question,
            "which DB?",
            "2026-11-24T10:00:00Z",
        );
        file(
            dir.path(),
            Kind::Question,
            "and the port?",
            "2026-11-24T10:05:00Z",
        );

        prompt(dir.path(), "postgres on 5432", "2026-11-24T10:30:00Z");

        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);
    }

    #[test]
    fn the_wait_names_the_kind_of_the_oldest_waiting_entry() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Question,
            "which DB?",
            "2026-11-24T10:00:00Z",
        );
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:05:00Z",
        );

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true),
            Some(Wait {
                kind: Kind::Question,
                at: "2026-11-24 10:00".into(),
                since: at("2026-11-24T10:00:00Z"),
                text: "which DB?".into(),
                more: 0,
            })
        );
    }

    #[test]
    fn a_request_before_a_start_is_not_waiting() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:00:00Z",
        );
        file(
            dir.path(),
            Kind::Question,
            "which DB?",
            "2026-11-24T10:01:00Z",
        );
        let start = Entry::new(at("2026-11-24T10:10:00Z"), Body::Start { resumed: false });
        FileMailboxes::at(dir.path())
            .append("lead-h", &start)
            .unwrap();

        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);
    }

    #[test]
    fn a_note_or_a_later_report_neither_waits_nor_answers() {
        let dir = tempfile::tempdir().unwrap();
        FileMailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T09:00:00Z"),
                    Body::report(Kind::Note, "starting"),
                ),
            )
            .unwrap();
        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);

        file(
            dir.path(),
            Kind::Question,
            "which DB?",
            "2026-11-24T10:00:00Z",
        );
        FileMailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T10:05:00Z"),
                    Body::report(Kind::Note, "still here"),
                ),
            )
            .unwrap();

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true).map(|w| w.since),
            Some(at("2026-11-24T10:00:00Z"))
        );
    }

    #[test]
    fn a_prompt_in_an_unmarked_pane_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();

        prompt(dir.path(), "hello", "2026-11-24T10:00:00Z");

        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn a_prompt_in_a_pane_the_ledger_gives_to_another_leaves_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:00:00Z",
        );
        let moved_on = ledger_of(vec![lead("lead-h", "w2:p5"), lead("other", "p-lead")]);

        prompt_in(
            &moved_on,
            dir.path(),
            "p-lead",
            "unrelated",
            "2026-11-24T10:05:00Z",
        );

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true).map(|w| w.kind),
            Some(Kind::Gate)
        );
        let (entries, _) = FileMailboxes::at(dir.path()).history("lead-h").unwrap();
        assert!(!entries.iter().any(|e| e.body == Body::Answered {}));
    }

    #[test]
    fn a_prompt_in_a_retired_lead_s_pane_answers_nothing() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:00:00Z",
        );
        let retired = AgentRecord {
            retired: true,
            ..lead("lead-h", "p-lead")
        };

        prompt_in(
            &ledger_of(vec![retired]),
            dir.path(),
            "p-lead",
            "hi",
            "2026-11-24T10:05:00Z",
        );

        let (entries, _) = FileMailboxes::at(dir.path()).history("lead-h").unwrap();
        assert!(!entries.iter().any(|e| e.body == Body::Answered {}));
    }

    #[test]
    fn a_captured_hand_back_answers_nothing_but_a_person_s_text_beside_it_or_a_tell_does() {
        let handback = crate::pane_label::tests::captured_handback();
        let answers = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            file(
                dir.path(),
                Kind::Question,
                "which DB?",
                "2026-12-24T17:38:00Z",
            );
            prompt(dir.path(), text, "2026-12-24T17:43:34Z");
            let (entries, _) = FileMailboxes::at(dir.path()).history("lead-h").unwrap();
            let answered = entries.iter().any(|e| e.body == Body::Answered {});
            let waits = wait(&FileMailboxes::at(dir.path()), "lead-h", true).is_some();
            assert_ne!(answered, waits, "{text}");
            answered
        };

        assert!(!answers(&handback));
        assert!(!answers(&format!("{handback}\n{handback}")));
        for text in [
            format!("use postgres\n{handback}"),
            format!("use postgres {handback}"),
            format!("{handback} use postgres"),
            format!("{handback}\nuse postgres"),
            format!("{handback}\n\nuse postgres"),
            format!("{handback}\nuse postgres\n{handback}"),
            format!("{handback} use postgres\n{handback}"),
            // A `loopherd tell` arrives as its bare text.
            "use postgres".to_string(),
        ] {
            assert!(answers(&text), "{text}");
        }
    }

    #[test]
    fn a_moved_lead_s_own_process_answers_under_its_old_pane_id() {
        let dir = tempfile::tempdir().unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:00:00Z",
        );
        let shell = Process { pid: 40, start: 7 };
        let moved = AgentRecord {
            env_pane_id: Some("p-lead".into()),
            env_pane_shell: Some(shell),
            ..lead("lead-h", "w2:p5")
        };
        let ledger = ledger_of(vec![moved]);
        let input = serde_json::json!({ "prompt": "go" }).to_string();

        prompted(
            &ledger,
            &FileMailboxes::at(dir.path()),
            "p-lead",
            &[],
            input.as_bytes(),
            at("2026-11-24T10:05:00Z"),
        )
        .unwrap();
        assert!(wait(&FileMailboxes::at(dir.path()), "lead-h", true).is_some());
        prompted(
            &ledger,
            &FileMailboxes::at(dir.path()),
            "p-lead",
            &[shell],
            input.as_bytes(),
            at("2026-11-24T10:06:00Z"),
        )
        .unwrap();

        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);
    }

    #[test]
    fn a_session_start_clears_every_mark_naming_the_lead_and_only_those() {
        let dir = tempfile::tempdir().unwrap();
        mark(&FileMailboxes::at(dir.path()), "p-old", "lead-h").unwrap();
        mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();
        mark(&FileMailboxes::at(dir.path()), "p-other", "lead-o").unwrap();

        assert_eq!(started(&FileMailboxes::at(dir.path()), "lead-h"), None);

        assert!(!mark_path(dir.path(), "p-old").exists());
        assert!(!mark_path(dir.path(), "p-lead").exists());
        assert_eq!(
            std::fs::read_to_string(mark_path(dir.path(), "p-other")).unwrap(),
            "lead-o"
        );
    }

    #[test]
    fn a_wait_filed_without_a_mark_is_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        FileMailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T10:00:00Z"),
                    Body::report(Kind::Gate, "Gate request: #9"),
                ),
            )
            .unwrap();

        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);

        mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();
        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true).map(|w| w.kind),
            Some(Kind::Gate)
        );
    }

    #[test]
    fn a_mark_rewrites_whole_leaving_no_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        mark(
            &FileMailboxes::at(dir.path()),
            "p-lead",
            "a-much-longer-lead-name",
        )
        .unwrap();

        mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();

        assert_eq!(
            std::fs::read_to_string(mark_path(dir.path(), "p-lead")).unwrap(),
            "lead-h"
        );
        assert!(!dir.path().join(".awaiting-p-lead.staged").exists());
        assert!(!dir.path().join(".awaiting-p-lead.new").exists());
    }

    #[test]
    fn a_staged_mark_an_older_binary_left_neither_waits_nor_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join(".awaiting-p.staged");
        std::fs::write(&staged, "lead-h").unwrap();
        FileMailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T10:00:00Z"),
                    Body::report(Kind::Gate, "Gate request: #9"),
                ),
            )
            .unwrap();

        assert_eq!(wait(&FileMailboxes::at(dir.path()), "lead-h", true), None);
        assert_eq!(started(&FileMailboxes::at(dir.path()), "lead-h"), None);
        assert_eq!(std::fs::read_to_string(&staged).unwrap(), "lead-h");
    }

    #[test]
    fn a_mark_waits_for_the_pane_s_lock() {
        let dir = tempfile::tempdir().unwrap();
        mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();
        let held = lock(dir.path(), "p-lead").unwrap();
        let marking = {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || mark(&FileMailboxes::at(&dir), "p-lead", "lead-o"))
        };
        std::thread::sleep(Duration::from_millis(100));

        assert_eq!(
            std::fs::read_to_string(mark_path(dir.path(), "p-lead")).unwrap(),
            "lead-h"
        );
        drop(held);
        marking.join().unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(mark_path(dir.path(), "p-lead")).unwrap(),
            "lead-o"
        );
    }

    #[test]
    fn an_unreadable_mark_doesn_t_hide_another_s_wait() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(mark_path(dir.path(), "p-dir")).unwrap();
        std::fs::write(mark_path(dir.path(), "p-bytes"), [0xff, 0xfe]).unwrap();
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:00:00Z",
        );

        assert_eq!(
            wait(&FileMailboxes::at(dir.path()), "lead-h", true).map(|w| w.kind),
            Some(Kind::Gate)
        );
    }

    #[cfg(unix)]
    fn plant_fifo(path: &Path) {
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    }

    /// Runs `f` on its own thread, failing rather than hanging when it blocks.
    fn within_a_second<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(f()));
        rx.recv_timeout(Duration::from_secs(1))
            .expect("blocked on the planted FIFO")
    }

    #[test]
    #[cfg(unix)]
    fn a_fifo_planted_at_a_mark_doesn_t_block_the_wait_or_hide_it() {
        let dir = tempfile::tempdir().unwrap();
        plant_fifo(&mark_path(dir.path(), "p-fifo"));
        file(
            dir.path(),
            Kind::Gate,
            "Gate request: #9",
            "2026-11-24T10:00:00Z",
        );
        let path = dir.path().to_path_buf();

        let found = within_a_second(move || wait(&FileMailboxes::at(&path), "lead-h", true));

        assert_eq!(found.map(|w| w.kind), Some(Kind::Gate));
    }

    #[test]
    #[cfg(unix)]
    fn a_fifo_planted_at_either_mailbox_file_doesn_t_block_the_wait() {
        for mailbox in ["lead-h/mailbox.jsonl", "lead-h.jsonl"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("lead-h")).unwrap();
            plant_fifo(&dir.path().join(mailbox));
            mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();
            let path = dir.path().to_path_buf();

            let found = within_a_second(move || wait(&FileMailboxes::at(&path), "lead-h", true));

            assert_eq!(found, None, "{mailbox}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_fifo_planted_at_a_mark_doesn_t_block_a_start() {
        let dir = tempfile::tempdir().unwrap();
        plant_fifo(&mark_path(dir.path(), "p-fifo"));
        mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();
        let path = dir.path().to_path_buf();

        let warning = within_a_second(move || started(&FileMailboxes::at(&path), "lead-h"));

        assert_eq!(warning, None);
        assert!(!mark_path(dir.path(), "p-lead").exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_fifo_planted_at_the_prompted_pane_s_mark_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        plant_fifo(&mark_path(dir.path(), "p-lead"));
        let path = dir.path().to_path_buf();

        let result = within_a_second(move || {
            let ledger = ledger_of(vec![lead("lead-h", "p-lead")]);
            let input = serde_json::json!({ "prompt": "go on" }).to_string();
            prompted(
                &ledger,
                &FileMailboxes::at(&path),
                "p-lead",
                &[],
                input.as_bytes(),
                at("2026-11-24T10:00:00Z"),
            )
            .map_err(|e| format!("{e:#}"))
        });

        let err = result.unwrap_err();
        assert!(err.contains("isn't a plain file"), "{err}");
    }

    #[test]
    fn a_start_clears_every_readable_mark_and_warns_of_one_it_can_t_clear() {
        let dir = tempfile::tempdir().unwrap();
        mark(&FileMailboxes::at(dir.path()), "p-stuck", "lead-h").unwrap();
        mark(&FileMailboxes::at(dir.path()), "p-lead", "lead-h").unwrap();
        std::fs::create_dir(mark_path(dir.path(), "p-dir")).unwrap();
        std::fs::remove_file(dir.path().join(".awaiting-p-stuck.lock")).unwrap();
        std::fs::create_dir(dir.path().join(".awaiting-p-stuck.lock")).unwrap();

        let warning = started(&FileMailboxes::at(dir.path()), "lead-h").unwrap();

        assert!(warning.contains(".awaiting-p-stuck.lock"), "{warning}");
        assert!(mark_path(dir.path(), "p-stuck").exists());
        assert!(!mark_path(dir.path(), "p-lead").exists());
    }

    #[test]
    fn a_start_gives_up_on_many_held_marks_once_its_budget_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let panes: Vec<String> = (0..500).map(|i| format!("p-{i}")).collect();
        for pane in &panes {
            mark(&FileMailboxes::at(dir.path()), pane, "lead-h").unwrap();
        }
        let _held: Vec<Held> = panes.iter().map(|p| lock(dir.path(), p).unwrap()).collect();

        let began = Instant::now();
        let warning = started_within(
            &FileMailboxes::at(dir.path()),
            "lead-h",
            Duration::from_millis(300),
        )
        .unwrap();

        let took = began.elapsed();
        assert!(took >= Duration::from_millis(300), "{took:?}");
        // Wide for a loaded runner, yet far below a wait of even 10 ms per mark.
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert!(
            warning.ends_with("; 499 more still held once 300ms ran out"),
            "{warning}"
        );
        assert!(warning.len() < 1000, "{} bytes", warning.len());
        for pane in &panes {
            assert!(mark_path(dir.path(), pane).exists());
        }
    }

    #[test]
    fn marked_panes_come_in_name_order_whatever_order_they_were_written() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        for pane in names {
            mark(&FileMailboxes::at(dir.path()), pane, "lead-h").unwrap();
        }

        let panes = marked_panes(&FileMailboxes::at(dir.path()), "lead-h").unwrap();

        assert_eq!(panes, names);
    }

    #[test]
    fn a_start_spent_on_a_held_mark_still_clears_the_free_ones() {
        let dir = tempfile::tempdir().unwrap();
        let free: Vec<String> = (0..50).map(|i| format!("p-{i}")).collect();
        for pane in free.iter().chain([&"a-held".to_string()]) {
            mark(&FileMailboxes::at(dir.path()), pane, "lead-h").unwrap();
        }
        let _held = lock(dir.path(), "a-held").unwrap();

        let warning = started_within(
            &FileMailboxes::at(dir.path()),
            "lead-h",
            Duration::from_millis(100),
        )
        .unwrap();

        assert!(warning.contains(".awaiting-a-held.lock"), "{warning}");
        assert!(!warning.contains("more"), "{warning}");
        assert!(mark_path(dir.path(), "a-held").exists());
        for pane in &free {
            assert!(!mark_path(dir.path(), pane).exists(), "{pane}");
        }
    }
}
