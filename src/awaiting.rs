//! A lead's question or gate request waits for the next prompt in its pane.
//! An `.awaiting-<pane>` mark in the mailboxes directory names the lead, so
//! a prompt in an unmarked pane costs one file check.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::ledger::{Ledger, Process};
use crate::lock::Lock;
use crate::report::{Body, Entry, Kind, Mailboxes};

/// What a lead has waited on since its last `answered` or `start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    /// The oldest waiting entry's kind: `Question` or `Gate`.
    pub kind: Kind,
    pub since: SystemTime,
}

/// Marks `pane` as the lead `lead` waiting for an answer there.
pub fn mark(dir: &Path, pane: &str, lead: &str) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let _lock = lock(dir, pane)?;
    let path = mark_path(dir, pane);
    // Written whole then renamed in, so a reader never sees a half-written mark.
    let staged = dir.join(format!(".awaiting-{pane}{STAGED}"));
    let mut file = crate::pane_label::open_regular(&staged)?;
    file.set_len(0)
        .and_then(|()| file.write_all(lead.as_bytes()))
        .with_context(|| format!("write {}", staged.display()))?;
    fs::rename(&staged, &path).with_context(|| format!("write {}", path.display()))
}

/// Answers the lead marked on `pane` for the prompt in a UserPromptSubmit
/// hook's `input`, unless that prompt is a finished background task's or
/// subagent's, or comes from a pane that isn't the lead's own per the ledger,
/// as a reused pane id's.
pub fn prompted(
    ledger: &dyn Ledger,
    mailboxes: &Mailboxes,
    pane: &str,
    lineage: &[Process],
    input: &[u8],
    now: SystemTime,
) -> Result<()> {
    let dir = mailboxes.reports_dir();
    if !mark_path(dir, pane).exists() {
        return Ok(());
    }
    let input: Option<serde_json::Value> = serde_json::from_slice(input).ok();
    let prompt = input.as_ref().and_then(|i| i["prompt"].as_str());
    if prompt.is_some_and(crate::pane_label::is_background_event) {
        return Ok(());
    }
    let _lock = lock(dir, pane)?;
    let path = mark_path(dir, pane);
    let Some(lead) = read_mark(&path)? else {
        return Ok(());
    };
    // The lead can write this directory, so its mark mustn't reach another path.
    crate::spawn::validate_name(&lead).with_context(|| format!("{}", path.display()))?;
    let own = ledger
        .entries()?
        .remove(&lead)
        .is_some_and(|r| !r.retired && r.is_own_pane(pane, lineage));
    if !own {
        return Ok(());
    }
    mailboxes.append(&lead, &Entry::new(now, Body::Answered {}))?;
    forget(&path)
}

/// Removes `pane`'s mark when it names `lead`; a warning line if that fails.
pub fn unmark(dir: &Path, pane: &str, lead: &str) -> Option<String> {
    if !mark_path(dir, pane).exists() {
        return None;
    }
    unmark_locked(dir, pane, lead)
        .err()
        .map(|e| format!("warning: {e:#}"))
}

/// Removes every mark naming `lead`, whose new session waits on nothing;
/// a warning naming any it couldn't remove.
pub fn started(dir: &Path, lead: &str) -> Option<String> {
    let panes = match marked_panes(dir, lead) {
        Ok(panes) => panes,
        Err(e) => return Some(format!("{e:#}")),
    };
    let failed: Vec<String> = panes
        .iter()
        .filter_map(|pane| unmark_locked(dir, pane, lead).err())
        .map(|e| format!("{e:#}"))
        .collect();
    (!failed.is_empty()).then(|| failed.join("; "))
}

/// The lead's oldest question or gate request after its last `answered` or
/// `start`, while a mark lets a prompt answer it: a wait nothing can end isn't shown.
pub fn wait(mailboxes: &Mailboxes, lead: &str) -> Option<Wait> {
    let (entries, _) = mailboxes.history(lead).ok()?;
    let mut oldest = None;
    for entry in &entries {
        match &entry.body {
            Body::Answered {} | Body::Start { .. } => oldest = None,
            Body::Question { .. } | Body::Gate { .. } if oldest.is_none() => oldest = Some(entry),
            _ => {}
        }
    }
    let (kind, _) = oldest?.report()?;
    let since = humantime::parse_rfc3339_weak(&oldest?.at).ok()?;
    if marked_panes(mailboxes.reports_dir(), lead).ok()?.is_empty() {
        return None;
    }
    Some(Wait { kind, since })
}

fn unmark_locked(dir: &Path, pane: &str, lead: &str) -> Result<()> {
    let _lock = lock(dir, pane)?;
    let path = mark_path(dir, pane);
    match read_mark(&path)? {
        Some(marked) if marked == lead => forget(&path),
        _ => Ok(()),
    }
}

/// The panes whose marks name `lead`, skipping marks that can't be read, as
/// junk the lead wrote into this directory.
fn marked_panes(dir: &Path, lead: &str) -> Result<Vec<String>> {
    let read = match fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        read => read.with_context(|| format!("read {}", dir.display()))?,
    };
    let mut panes = vec![];
    for entry in read {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let name = entry.file_name();
        let Some(pane) = name
            .to_str()
            .and_then(|n| n.strip_prefix(".awaiting-"))
            .filter(|p| !p.ends_with(LOCK) && !p.ends_with(STAGED))
        else {
            continue;
        };
        if read_mark(&entry.path()).ok().flatten().as_deref() == Some(lead) {
            panes.push(pane.to_string());
        }
    }
    Ok(panes)
}

fn read_mark(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        read => read
            .map(Some)
            .with_context(|| format!("read {}", path.display())),
    }
}

fn forget(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        removed => removed.with_context(|| format!("remove {}", path.display())),
    }
}

fn mark_path(dir: &Path, pane: &str) -> PathBuf {
    dir.join(format!(".awaiting-{pane}"))
}

const LOCK: &str = ".lock";
const STAGED: &str = ".staged";

/// The lead can write this directory, so a lock it holds must not stall its broker for long.
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

fn lock(dir: &Path, pane: &str) -> Result<Lock> {
    let path = dir.join(format!(".awaiting-{pane}{LOCK}"));
    let file = crate::pane_label::open_regular(&path)?;
    Lock::wait(file, LOCK_TIMEOUT).with_context(|| format!("lock {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{AgentRecord, MemLedger, Role};
    use crate::report::{Body, Entry};

    fn lead(name: &str, pane: &str) -> AgentRecord {
        AgentRecord {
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
            template: None,
            params: None,
            socket: None,
            process: None,
            role: Some(Role::Lead),
            attended: None,
            no_slot: false,
            after_merge: None,
            unsandboxed: None,
            sockets_unblocked: None,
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
        Mailboxes::at(dir)
            .append("lead-h", &Entry::new(at(when), Body::report(kind, text)))
            .unwrap();
        mark(dir, "p-lead", "lead-h").unwrap();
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
            &Mailboxes::at(dir),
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
            wait(&Mailboxes::at(dir.path()), "lead-h"),
            Some(Wait {
                kind: Kind::Gate,
                since: at("2026-11-24T23:22:00Z")
            })
        );

        prompt(dir.path(), "gate #9 passed", "2026-11-24T23:40:00Z");

        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);
        let (entries, _) = Mailboxes::at(dir.path()).history("lead-h").unwrap();
        assert_eq!(
            entries.last(),
            Some(&Entry::new(at("2026-11-24T23:40:00Z"), Body::Answered {}))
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
            wait(&Mailboxes::at(dir.path()), "lead-h").map(|w| w.kind),
            Some(Kind::Gate)
        );
        prompt(dir.path(), "go on", "2026-11-24T23:41:00Z");
        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);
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

        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);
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
            wait(&Mailboxes::at(dir.path()), "lead-h"),
            Some(Wait {
                kind: Kind::Question,
                since: at("2026-11-24T10:00:00Z")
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
        Mailboxes::at(dir.path()).append("lead-h", &start).unwrap();

        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);
    }

    #[test]
    fn a_note_or_a_later_report_neither_waits_nor_answers() {
        let dir = tempfile::tempdir().unwrap();
        Mailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T09:00:00Z"),
                    Body::report(Kind::Note, "starting"),
                ),
            )
            .unwrap();
        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);

        file(
            dir.path(),
            Kind::Question,
            "which DB?",
            "2026-11-24T10:00:00Z",
        );
        Mailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T10:05:00Z"),
                    Body::report(Kind::Note, "still here"),
                ),
            )
            .unwrap();

        assert_eq!(
            wait(&Mailboxes::at(dir.path()), "lead-h").map(|w| w.since),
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
            wait(&Mailboxes::at(dir.path()), "lead-h").map(|w| w.kind),
            Some(Kind::Gate)
        );
        let (entries, _) = Mailboxes::at(dir.path()).history("lead-h").unwrap();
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

        let (entries, _) = Mailboxes::at(dir.path()).history("lead-h").unwrap();
        assert!(!entries.iter().any(|e| e.body == Body::Answered {}));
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
            &Mailboxes::at(dir.path()),
            "p-lead",
            &[],
            input.as_bytes(),
            at("2026-11-24T10:05:00Z"),
        )
        .unwrap();
        assert!(wait(&Mailboxes::at(dir.path()), "lead-h").is_some());
        prompted(
            &ledger,
            &Mailboxes::at(dir.path()),
            "p-lead",
            &[shell],
            input.as_bytes(),
            at("2026-11-24T10:06:00Z"),
        )
        .unwrap();

        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);
    }

    #[test]
    fn a_session_start_clears_every_mark_naming_the_lead_and_only_those() {
        let dir = tempfile::tempdir().unwrap();
        mark(dir.path(), "p-old", "lead-h").unwrap();
        mark(dir.path(), "p-lead", "lead-h").unwrap();
        mark(dir.path(), "p-other", "lead-o").unwrap();

        assert_eq!(started(dir.path(), "lead-h"), None);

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
        Mailboxes::at(dir.path())
            .append(
                "lead-h",
                &Entry::new(
                    at("2026-11-24T10:00:00Z"),
                    Body::report(Kind::Gate, "Gate request: #9"),
                ),
            )
            .unwrap();

        assert_eq!(wait(&Mailboxes::at(dir.path()), "lead-h"), None);

        mark(dir.path(), "p-lead", "lead-h").unwrap();
        assert_eq!(
            wait(&Mailboxes::at(dir.path()), "lead-h").map(|w| w.kind),
            Some(Kind::Gate)
        );
    }

    #[test]
    fn a_mark_rewrites_whole_leaving_no_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        mark(dir.path(), "p-lead", "a-much-longer-lead-name").unwrap();

        mark(dir.path(), "p-lead", "lead-h").unwrap();

        assert_eq!(
            std::fs::read_to_string(mark_path(dir.path(), "p-lead")).unwrap(),
            "lead-h"
        );
        assert!(!dir.path().join(".awaiting-p-lead.staged").exists());
    }

    #[test]
    fn a_mark_waits_for_the_pane_s_lock() {
        let dir = tempfile::tempdir().unwrap();
        mark(dir.path(), "p-lead", "lead-h").unwrap();
        let held = lock(dir.path(), "p-lead").unwrap();
        let marking = {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || mark(&dir, "p-lead", "lead-o"))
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
            wait(&Mailboxes::at(dir.path()), "lead-h").map(|w| w.kind),
            Some(Kind::Gate)
        );
    }

    #[test]
    fn a_start_clears_every_readable_mark_and_warns_of_one_it_can_t_clear() {
        let dir = tempfile::tempdir().unwrap();
        mark(dir.path(), "p-stuck", "lead-h").unwrap();
        mark(dir.path(), "p-lead", "lead-h").unwrap();
        std::fs::create_dir(mark_path(dir.path(), "p-dir")).unwrap();
        std::fs::remove_file(dir.path().join(".awaiting-p-stuck.lock")).unwrap();
        std::fs::create_dir(dir.path().join(".awaiting-p-stuck.lock")).unwrap();

        let warning = started(dir.path(), "lead-h").unwrap();

        assert!(warning.contains(".awaiting-p-stuck.lock"), "{warning}");
        assert!(mark_path(dir.path(), "p-stuck").exists());
        assert!(!mark_path(dir.path(), "p-lead").exists());
    }
}
