//! herdr's `blocked` and `gone` as mailbox entries. The herdr plugin's event
//! hook records them as they happen, and a watch's poll records what it sees
//! first; a watch prints them only from the mailbox, so each prints once.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use crate::ledger::{AgentRecord, Ledger, Process};
use crate::notify;
use crate::report::{Body, Entry, Mailboxes, member_in};

/// The suffix of the mark `<member>.block-recorded`, present while the
/// member's current block has its `blocked` entry.
pub const BLOCK_RECORDED: &str = "block-recorded";

/// Records the herdr event `event`, as `HERDR_PLUGIN_EVENT` names it, with
/// `json` from `HERDR_PLUGIN_EVENT_JSON`, for the non-retired members of the
/// herdr at `socket` in its pane, tab or workspace, and follows such a
/// member's pane moved to another tab or workspace in the ledger. Anything
/// else records nothing. `pane_shell` reads a pane's shell process from herdr.
pub fn event_hook(
    ledger: &mut dyn Ledger,
    mailboxes: &dyn Mailboxes,
    event: &str,
    json: &str,
    socket: Option<&Path>,
    now: SystemTime,
    pane_shell: &dyn Fn(&str) -> Result<Option<Process>>,
) -> Result<()> {
    let envelope: Value = serde_json::from_str(json).context("parse HERDR_PLUGIN_EVENT_JSON")?;
    let data = &envelope["data"];
    let entries = ledger.entries()?;
    let (key, held_in): (_, fn(&AgentRecord) -> Option<&str>) = match event {
        "tab.closed" => ("tab_id", |m| m.tab_id.as_deref()),
        "workspace.closed" => ("workspace_id", |m| Some(&m.workspace)),
        "pane.moved" => {
            return follow_move(ledger, &entries, mailboxes, data, socket, now, pane_shell);
        }
        _ => return pane_event(&entries, ledger.host(), mailboxes, event, data, socket, now),
    };
    let Some(id) = data[key].as_str() else {
        return Ok(());
    };
    let closed = match event {
        "tab.closed" => Closed::Tab(id),
        _ => Closed::Workspace(id),
    };
    let failed: Vec<String> = entries
        .values()
        .filter(|m| {
            !m.retired
                && m.hosted_elsewhere(ledger.host()).is_none()
                && m.socket.is_some() == socket.is_some()
                && m.on_herdr(socket)
                && held_in(m) == Some(id)
        })
        .filter_map(|m| record_closed_gone(&*ledger, mailboxes, &m.name, closed, now).err())
        .map(|e| format!("{e:#}"))
        .collect();
    match failed.is_empty() {
        true => Ok(()),
        false => Err(anyhow!(failed.join("; "))),
    }
}

/// Points the member at its pane's new pane, tab and workspace. A move to
/// another workspace gives the pane a new id, while the agent keeps the old
/// one in `$HERDR_PANE_ID`, so that one is kept as `env_pane_id` with the
/// pane's shell, whose descendants alone carry it. Retracts a `gone` that
/// closing the tab or workspace it left recorded first.
fn follow_move(
    ledger: &mut dyn Ledger,
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
    data: &Value,
    socket: Option<&Path>,
    now: SystemTime,
    pane_shell: &dyn Fn(&str) -> Result<Option<Process>>,
) -> Result<()> {
    let (Some(previous_pane), Some(previous_tab), Some(pane), Some(tab)) = (
        data["previous_pane_id"].as_str(),
        data["previous_tab_id"].as_str(),
        data["pane"]["pane_id"].as_str(),
        data["pane"]["tab_id"].as_str(),
    ) else {
        return Ok(());
    };
    let workspaces = (
        data["previous_workspace_id"].as_str(),
        data["pane"]["workspace_id"].as_str(),
    );
    let workspace = match workspaces {
        _ if pane == previous_pane => None,
        (Some(previous), Some(workspace)) => Some((previous, workspace)),
        _ => return Ok(()),
    };
    let Some(member) = member_in(entries, previous_pane, socket, ledger.host()) else {
        return Ok(());
    };
    let previous_workspace = data["previous_workspace_id"].as_str();
    let shell = (workspace.is_some() && member.env_pane_id.is_none()).then(|| pane_shell(pane));
    let mut followed = false;
    let mut kept_old_id = false;
    // Hooks run unordered, so a late event for a place the member already left is skipped.
    ledger.update(&member.name, &mut |m| {
        let still_there = m.pane_id == previous_pane
            && m.tab_id.as_deref().is_none_or(|t| t == previous_tab)
            && workspace.is_none_or(|(previous, _)| m.workspace == previous);
        followed = !m.retired && still_there;
        if !followed {
            return Ok(());
        }
        if let Some((_, workspace)) = workspace {
            if m.env_pane_id.is_none() {
                kept_old_id = true;
                m.env_pane_id = Some(previous_pane.into());
                m.env_pane_shell = shell.as_ref().and_then(|s| *s.as_ref().ok()?);
            }
            m.pane_id = pane.into();
            m.workspace = workspace.into();
            // The payload has no label, and the old one names another workspace.
            m.workspace_label = None;
        }
        m.tab_id = Some(tab.into());
        Ok(())
    })?;
    if !followed {
        return Ok(());
    }
    let left = |body: &Body| match body {
        Body::Gone { tab: Some(t), .. } => t == previous_tab,
        Body::Gone {
            workspace: Some(w), ..
        } => Some(w.as_str()) == previous_workspace,
        _ => false,
    };
    mailboxes.append_unless(&member.name, &Entry::new(now, Body::Moved {}), &|entries| {
        // A gone for a place this live pane left is false whatever came after it.
        let last = entries
            .iter()
            .rev()
            .find(|e| matches!(e.body, Body::Gone { .. } | Body::Moved {}));
        !last.is_some_and(|e| left(&e.body))
    })?;
    let unread = |why: String| {
        anyhow!(
            "{} followed to {pane}, but {why}, so its old pane id {previous_pane} matches no process",
            member.name
        )
    };
    match shell.filter(|_| kept_old_id) {
        Some(Err(e)) => Err(unread(format!("its shell couldn't be read: {e:#}"))),
        Some(Ok(None)) => Err(unread("herdr reports no shell for it".into())),
        _ => Ok(()),
    }
}

fn pane_event(
    entries: &BTreeMap<String, AgentRecord>,
    here: Option<&str>,
    mailboxes: &dyn Mailboxes,
    event: &str,
    data: &Value,
    socket: Option<&Path>,
    now: SystemTime,
) -> Result<()> {
    let Some(pane) = data["pane_id"].as_str() else {
        return Ok(());
    };
    let Some(member) = member_in(entries, pane, socket, here) else {
        return Ok(());
    };
    match (event, data["agent_status"].as_str()) {
        ("pane.agent_status_changed", Some("blocked")) => {
            record_blocked(mailboxes, &member.name, now)?;
        }
        ("pane.agent_status_changed", Some("working" | "idle" | "done")) => {
            notify::forget_block(mailboxes, &member.name)?;
        }
        ("pane.exited", _) => {
            record_gone(mailboxes, &member.name, None, now)?;
        }
        ("pane.closed", _) => {
            record_gone(mailboxes, &member.name, Some(pane), now)?;
        }
        _ => {}
    }
    Ok(())
}

/// Appends a `blocked` entry to `name`'s mailbox unless its current block
/// already has one, carrying the reason [`note_block_reason`] left for it
/// if that is fresh. Returns whether it appended. A note it couldn't remove
/// is an error after the entry is appended, and the block stays recorded.
pub fn record_blocked(mailboxes: &dyn Mailboxes, name: &str, now: SystemTime) -> Result<bool> {
    record(mailboxes, name, now, false)
}

/// [`record_blocked`] for a block a watch reads at its first poll, which may
/// not be the block a `block-recorded` mark left from before it is for.
pub fn record_blocked_at_start(
    mailboxes: &dyn Mailboxes,
    name: &str,
    now: SystemTime,
) -> Result<bool> {
    record(mailboxes, name, now, true)
}

fn record(mailboxes: &dyn Mailboxes, name: &str, now: SystemTime, at_start: bool) -> Result<bool> {
    let marks = mailboxes.marks();
    // The hook notes under this lock too, so a note lands wholly before or after the sighting.
    let noted = marks.hold(name, BLOCK_REASON, crate::lock::BRIEF)?;
    let note = noted.read().ok().flatten();
    let marked = marks.create_new(name, BLOCK_RECORDED)?;
    // Recording a block takes its note, so a note beside the mark is a later request's,
    // unless it predates the last entry: one whose removal failed.
    let after_ended = !marked
        && at_start
        && note
            .as_deref()
            .is_some_and(|note| noted_since_last_block(mailboxes, name, note));
    if !marked && !after_ended {
        return Ok(false);
    }
    if after_ended {
        // The notify mark is the ended block's too, and would stop this one's notification.
        marks.remove(name, "blocked")?;
    }
    let reason = note.as_deref().and_then(|note| fresh_reason(note, now));
    let entry = Entry::new(now, Body::Blocked { reason });
    if let Err(e) = mailboxes.append(name, &entry) {
        // Unrecorded, the next blocked event or poll records it again.
        if marked {
            let _ = marks.remove(name, BLOCK_RECORDED);
        }
        return Err(e);
    }
    noted.remove().with_context(|| {
        format!("recorded {name} blocked, but couldn't remove its noted reason")
    })?;
    Ok(true)
}

/// Whether `note` was made after `name`'s last `blocked` entry, or it has
/// none. A note or mailbox it can't read counts as not later.
fn noted_since_last_block(mailboxes: &dyn Mailboxes, name: &str, note: &str) -> bool {
    let at = |at: &str| humantime::parse_rfc3339(at).ok();
    let Some(noted) = serde_json::from_str::<Entry>(note)
        .ok()
        .and_then(|n| at(&n.at))
    else {
        return false;
    };
    let Ok((entries, _)) = mailboxes.history(name) else {
        return false;
    };
    entries
        .iter()
        .rev()
        .find(|e| matches!(e.body, Body::Blocked { .. }))
        .and_then(|e| at(&e.at))
        .is_none_or(|last| noted > last)
}

/// [`record_blocked`] for a block seen with `reason` still showing, which no
/// hook gives; a fresh reason the hook noted is preferred to it. A block
/// already recorded bare gets the reason appended, one recorded with a
/// reason is left. Returns whether it appended.
pub fn record_blocked_with(
    mailboxes: &dyn Mailboxes,
    name: &str,
    reason: &str,
    now: SystemTime,
) -> Result<bool> {
    let marks = mailboxes.marks();
    let noted = marks.hold(name, BLOCK_REASON, crate::lock::BRIEF)?;
    let hooked = noted
        .read()
        .ok()
        .flatten()
        .and_then(|n| fresh_reason(&n, now));
    let entry = Entry::new(
        now,
        Body::Blocked {
            reason: Some(hooked.clone().unwrap_or_else(|| reason.to_string())),
        },
    );
    let marked = marks.create_new(name, BLOCK_RECORDED)?;
    if !marked {
        let (entries, _) = mailboxes.history(name)?;
        let bare = entries.iter().rev().find_map(|e| match &e.body {
            Body::Blocked { reason } => Some(reason.is_none()),
            _ => None,
        });
        if bare != Some(true) {
            return Ok(false);
        }
        mailboxes.append(name, &entry)?;
    } else if let Err(e) = mailboxes.append(name, &entry) {
        let _ = marks.remove(name, BLOCK_RECORDED);
        return Err(e);
    }
    // Recording a block takes its note, as `record_blocked` does; a note left
    // beside the mark would read as a later request.
    if marked || hooked.is_some() {
        noted.remove().with_context(|| {
            format!("recorded {name} blocked, but couldn't remove its noted reason")
        })?;
    }
    Ok(true)
}

/// The suffix of `<member>.block-reason`, the reason the permission hook
/// left for the block herdr has yet to see.
pub const BLOCK_REASON: &str = "block-reason";

/// How long a noted reason waits for herdr to see its block: the hook runs
/// before the dialog shows, and a request no dialog follows leaves one.
const DIALOG_GRACE: Duration = Duration::from_secs(15);

/// Leaves `reason` for `name`'s next recorded block, replacing any earlier
/// one, without waking a watch: the request may never show a dialog. A block
/// herdr saw first, recorded bare within the grace, gets the reason appended.
pub fn note_block_reason(
    mailboxes: &dyn Mailboxes,
    name: &str,
    reason: &str,
    now: SystemTime,
) -> Result<()> {
    let entry = Entry::new(
        now,
        Body::Blocked {
            reason: Some(reason.to_string()),
        },
    );
    let noting = mailboxes
        .marks()
        .hold(name, BLOCK_REASON, crate::lock::BRIEF)?;
    if just_recorded_bare(mailboxes, name, now) {
        return mailboxes.append(name, &entry);
    }
    noting.write(&serde_json::to_string(&entry)?)
}

/// Whether `name`'s marked block has a `blocked` entry with no reason, made
/// under [`DIALOG_GRACE`] before `now`.
fn just_recorded_bare(mailboxes: &dyn Mailboxes, name: &str, now: SystemTime) -> bool {
    if !mailboxes.marks().exists(name, BLOCK_RECORDED) {
        return false;
    }
    let Ok((entries, _)) = mailboxes.history(name) else {
        return false;
    };
    entries.iter().rev().find_map(|e| match &e.body {
        Body::Blocked { reason: None } => Some(fresh(e, now)),
        Body::Blocked { .. } => Some(false),
        _ => None,
    }) == Some(true)
}

fn fresh(entry: &Entry, now: SystemTime) -> bool {
    humantime::parse_rfc3339(&entry.at)
        .is_ok_and(|at| now.duration_since(at).unwrap_or_default() < DIALOG_GRACE)
}

/// Whether `name` has a readable reason noted and not yet taken, however
/// old: its dialog may have shown while no watch ran.
pub fn block_noted(mailboxes: &dyn Mailboxes, name: &str) -> bool {
    matches!(mailboxes.marks().read(name, BLOCK_REASON), Ok(Some(_)))
}

/// The reason in `note`, if it is under [`DIALOG_GRACE`] old at `now`.
fn fresh_reason(note: &str, now: SystemTime) -> Option<String> {
    let note: Entry = serde_json::from_str(note).ok()?;
    if !fresh(&note, now) {
        return None;
    }
    match note.body {
        Body::Blocked { reason } => reason,
        _ => None,
    }
}

/// The reason `name` is blocked, as `entries` (its mailbox) last recorded it
/// for the block still marked beside the mailboxes.
pub fn block_reason<'a>(
    mailboxes: &dyn Mailboxes,
    name: &str,
    entries: &'a [Entry],
) -> Option<&'a str> {
    // A note beside the mark is a request made after the marked block.
    if !mailboxes.marks().exists(name, BLOCK_RECORDED) || block_noted(mailboxes, name) {
        return None;
    }
    entries.iter().rev().find_map(|e| match &e.body {
        Body::Blocked { reason } => Some(reason.as_deref()),
        _ => None,
    })?
}

/// Appends a `gone` entry to `name`'s mailbox, holding `closed` when its
/// pane was closed, unless one is there with no sign of life after it.
/// Returns whether it appended.
fn record_gone(
    mailboxes: &dyn Mailboxes,
    name: &str,
    closed: Option<&str>,
    now: SystemTime,
) -> Result<bool> {
    let gone = Entry::new(
        now,
        Body::Gone {
            pane: closed.map(Into::into),
            tab: None,
            workspace: None,
        },
    );
    mailboxes.append_unless(name, &gone, &already_gone)
}

#[derive(Clone, Copy)]
enum Closed<'a> {
    Tab(&'a str),
    Workspace(&'a str),
}

/// [`record_gone`] for `name` found in the `closed` tab or workspace, unless
/// the ledger, read under the mailbox lock, no longer holds it there.
fn record_closed_gone(
    ledger: &dyn Ledger,
    mailboxes: &dyn Mailboxes,
    name: &str,
    closed: Closed,
    now: SystemTime,
) -> Result<bool> {
    let (body, still_in): (_, fn(&AgentRecord, &str) -> bool) = match closed {
        Closed::Tab(tab) => (
            Body::Gone {
                pane: None,
                tab: Some(tab.into()),
                workspace: None,
            },
            |m, tab| m.tab_id.as_deref() == Some(tab),
        ),
        Closed::Workspace(workspace) => (
            Body::Gone {
                pane: None,
                tab: None,
                workspace: Some(workspace.into()),
            },
            |m, workspace| m.workspace == workspace,
        ),
    };
    let (Closed::Tab(id) | Closed::Workspace(id)) = closed;
    mailboxes.append_unless(name, &Entry::new(now, body), &|entries| {
        let moved_out = ledger
            .entries()
            .is_ok_and(|e| e.get(name).is_some_and(|m| !still_in(m, id)));
        moved_out || already_gone(entries)
    })
}

fn already_gone(entries: &[Entry]) -> bool {
    entries
        .iter()
        .rev()
        .find(|e| gone_or_alive(&e.body))
        .is_some_and(|e| matches!(e.body, Body::Gone { .. }))
}

/// Whether `body` is a `gone` or a sign of life: written by the member
/// itself, a start of its Claude, or a move of its pane. A note may come
/// from loopherd, as a revive's to a lead does.
fn gone_or_alive(body: &Body) -> bool {
    match body {
        Body::Start { .. }
        | Body::Stop(_)
        | Body::Blocked { .. }
        | Body::Done { .. }
        | Body::Question { .. }
        | Body::Handoff { .. }
        | Body::Gate { .. }
        | Body::Moved {}
        | Body::Gone { .. } => true,
        Body::Note { .. }
        | Body::Land { .. }
        | Body::Answered {}
        | Body::Usage { .. }
        | Body::SubagentStart(_)
        | Body::SubagentStop(_)
        | Body::Missing { .. } => false,
    }
}

/// Whether a `moved` in `later`, the entries after a `gone`, retracts it.
pub fn retracted(later: &[Entry]) -> bool {
    later
        .iter()
        .find(|e| matches!(e.body, Body::Gone { .. } | Body::Moved {}))
        .is_some_and(|e| matches!(e.body, Body::Moved {}))
}

/// Appends a `gone` entry to `name`'s mailbox, holding `closed` when its
/// pane was closed, unless one is there from `seen_live` on, when a watch
/// last saw the member live: a member back in its pane without a start can
/// go again. A retracted `gone` doesn't count.
pub fn record_gone_after(
    mailboxes: &dyn Mailboxes,
    name: &str,
    now: SystemTime,
    seen_live: SystemTime,
    closed: Option<&str>,
) -> Result<bool> {
    let gone = Entry::new(
        now,
        Body::Gone {
            pane: closed.map(Into::into),
            tab: None,
            workspace: None,
        },
    );
    mailboxes.append_unless(name, &gone, &|entries| {
        entries.iter().enumerate().any(|(i, e)| {
            matches!(e.body, Body::Gone { .. })
                && !retracted(&entries[i + 1..])
                && humantime::parse_rfc3339_weak(&e.at).is_ok_and(|at| at >= seen_live)
        })
    })
}
#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::cell::Cell;
    use std::fs;
    use std::time::Duration;

    use super::*;
    use crate::ledger::{MemLedger, RemovedHerd};

    const SOCKET: &str = "/run/herdr/herdr.sock";

    fn no_shell(_: &str) -> Result<Option<Process>> {
        Ok(None)
    }

    const SHELL: Process = Process {
        pid: 20,
        start: 200,
    };

    fn moved_to_w2(
        ledger: &mut dyn Ledger,
        pane_shell: &dyn Fn(&str) -> Result<Option<Process>>,
    ) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let moved = r#"{"event":"pane_moved","data":{"pane":{"pane_id":"w2:p3",
            "tab_id":"w2:t1","workspace_id":"w2"},"previous_pane_id":"w1:p1",
            "previous_tab_id":"w1:t1","previous_workspace_id":"w1"}}"#;
        let socket = Some(Path::new(SOCKET));
        event_hook(
            ledger,
            &FileMailboxes::at(dir.path()),
            "pane.moved",
            moved,
            socket,
            SystemTime::now(),
            pane_shell,
        )
    }

    #[test]
    fn a_move_to_another_workspace_keeps_the_old_pane_id_for_the_panes_shell_alone() {
        let mut ledger = lh_1_in("w1:t1");
        let asked = std::cell::RefCell::new(vec![]);

        moved_to_w2(&mut ledger, &|pane| {
            asked.borrow_mut().push(pane.to_string());
            Ok(Some(SHELL))
        })
        .unwrap();

        assert_eq!(*asked.borrow(), ["w2:p3"]);
        let lh_1 = &ledger.0["lh-1"];
        assert!(lh_1.is_own_pane(
            "w1:p1",
            &[
                Process {
                    pid: 30,
                    start: 300
                },
                SHELL
            ]
        ));
        assert!(!lh_1.is_own_pane(
            "w1:p1",
            &[Process {
                pid: 20,
                start: 910
            }]
        ));
    }

    #[test]
    fn a_move_whose_shell_cant_be_read_is_followed_and_its_old_id_matches_nothing() {
        let mut ledger = lh_1_in("w1:t1");

        let err = moved_to_w2(&mut ledger, &|_| Err(anyhow!("herdr is down"))).unwrap_err();

        assert!(format!("{err:#}").contains("herdr is down"), "{err:#}");
        let lh_1 = &ledger.0["lh-1"];
        assert_eq!(lh_1.pane_id, "w2:p3");
        assert!(!lh_1.is_own_pane("w1:p1", &[SHELL]));
    }

    #[test]
    fn a_move_that_finds_the_old_id_already_kept_reports_no_shell_error() {
        let mut now = lh_1_in("w1:t1");
        let kept = now.0.get_mut("lh-1").unwrap();
        kept.env_pane_id = Some("w0:p9".into());
        kept.env_pane_shell = Some(SHELL);
        let mut ledger = Moving {
            stale: lh_1_in("w1:t1"),
            now,
            read: Cell::new(false),
        };

        moved_to_w2(&mut ledger, &|_| Err(anyhow!("herdr is down"))).unwrap();

        let lh_1 = &ledger.now.0["lh-1"];
        assert_eq!(lh_1.pane_id, "w2:p3");
        assert!(lh_1.is_own_pane("w0:p9", &[SHELL]));
    }

    fn lh_1_in(tab: &str) -> MemLedger {
        let record: AgentRecord = serde_json::from_value(serde_json::json!({
            "name": "lh-1", "pane_id": "w1:p1", "tab_id": tab, "session_id": null,
            "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
            "prompt_sent": true, "created": "2026-11-01T00:00:00Z", "socket": SOCKET,
        }))
        .unwrap();
        MemLedger(BTreeMap::from([("lh-1".into(), record)]), vec![])
    }

    /// Answers its first read from `stale`, and later ones from `now`, as
    /// when a move hook lands between a close hook's reads.
    struct Moving {
        stale: MemLedger,
        now: MemLedger,
        read: Cell<bool>,
    }

    impl Ledger for Moving {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            match self.read.replace(true) {
                false => self.stale.entries(),
                true => self.now.entries(),
            }
        }
        fn record(&mut self, _: AgentRecord) -> Result<()> {
            unreachable!()
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.now.update(name, change)
        }
        fn remove_herd(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<RemovedHerd> {
            unreachable!()
        }
        fn started(
            &mut self,
            _: &dyn crate::report::Mailboxes,
            _: &str,
            _: SystemTime,
            _: bool,
        ) -> Result<Option<String>> {
            unreachable!()
        }
    }

    fn kinds(dir: &Path) -> Vec<String> {
        let path = dir.join("lh-1/mailbox.jsonl");
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["kind"].to_string())
            .collect()
    }

    #[test]
    fn a_tab_close_whose_move_lands_after_its_first_read_records_no_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Moving {
            stale: lh_1_in("w1:t1"),
            now: lh_1_in("w1:t4"),
            read: Cell::new(false),
        };
        let closed = r#"{"event":"tab_closed","data":{"tab_id":"w1:t1","workspace_id":"w1"}}"#;

        let socket = Some(Path::new(SOCKET));
        event_hook(
            &mut ledger,
            &FileMailboxes::at(dir.path()),
            "tab.closed",
            closed,
            socket,
            SystemTime::now(),
            &no_shell,
        )
        .unwrap();

        assert!(kinds(dir.path()).is_empty());
    }

    #[test]
    fn a_retracted_gone_does_not_stop_a_watch_recording_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_in("w1:t1");
        let socket = Some(Path::new(SOCKET));
        let seen_live = SystemTime::now();
        let then = seen_live + Duration::from_secs(1);
        let closed = r#"{"event":"tab_closed","data":{"tab_id":"w1:t1","workspace_id":"w1"}}"#;
        let moved = r#"{"event":"pane_moved","data":{"pane":{"pane_id":"w1:p1",
            "tab_id":"w1:t4","workspace_id":"w1"},"previous_pane_id":"w1:p1",
            "previous_tab_id":"w1:t1","previous_workspace_id":"w1"}}"#;
        event_hook(
            &mut ledger,
            &FileMailboxes::at(dir.path()),
            "tab.closed",
            closed,
            socket,
            then,
            &no_shell,
        )
        .unwrap();
        event_hook(
            &mut ledger,
            &FileMailboxes::at(dir.path()),
            "pane.moved",
            moved,
            socket,
            then,
            &no_shell,
        )
        .unwrap();

        let recorded = record_gone_after(
            &FileMailboxes::at(dir.path()),
            "lh-1",
            then,
            seen_live,
            None,
        )
        .unwrap();

        assert!(recorded);
        assert_eq!(kinds(dir.path()), [r#""gone""#, r#""moved""#, r#""gone""#]);
    }

    fn status_changed(ledger: &mut MemLedger, dir: &Path, status: &str) {
        let json = format!(
            r#"{{"event":"pane_agent_status_changed","data":{{"pane_id":"w1:p1","agent_status":"{status}"}}}}"#
        );
        let event = "pane.agent_status_changed";
        let socket = Some(Path::new(SOCKET));
        event_hook(
            ledger,
            &FileMailboxes::at(dir),
            event,
            &json,
            socket,
            SystemTime::now(),
            &no_shell,
        )
        .unwrap();
    }

    fn reason_now(dir: &Path) -> Option<String> {
        let (entries, _) = FileMailboxes::at(dir).history("lh-1").unwrap();
        block_reason(&FileMailboxes::at(dir), "lh-1", &entries).map(str::to_string)
    }

    #[test]
    fn a_recorded_reason_holds_while_blocked_and_clears_on_the_next_status_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_in("w1:t1");

        note_block_reason(
            &FileMailboxes::at(dir.path()),
            "lh-1",
            "permission: Bash rm x",
            SystemTime::now(),
        )
        .unwrap();
        status_changed(&mut ledger, dir.path(), "blocked");
        assert_eq!(
            reason_now(dir.path()).as_deref(),
            Some("permission: Bash rm x")
        );

        status_changed(&mut ledger, dir.path(), "working");
        assert_eq!(reason_now(dir.path()), None);

        status_changed(&mut ledger, dir.path(), "blocked");
        assert_eq!(reason_now(dir.path()), None);
    }

    #[test]
    fn a_noted_reason_records_nothing_until_herdr_sees_the_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_in("w1:t1");

        note_block_reason(
            &FileMailboxes::at(dir.path()),
            "lh-1",
            "permission: Bash rm x",
            SystemTime::now(),
        )
        .unwrap();
        assert!(kinds(dir.path()).is_empty());

        status_changed(&mut ledger, dir.path(), "blocked");
        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
        assert_eq!(
            reason_now(dir.path()).as_deref(),
            Some("permission: Bash rm x")
        );
    }

    #[test]
    fn a_second_block_takes_its_own_reason_or_none_not_the_firsts() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_in("w1:t1");
        let note = |reason| {
            note_block_reason(
                &FileMailboxes::at(dir.path()),
                "lh-1",
                reason,
                SystemTime::now(),
            )
            .unwrap()
        };

        note("permission: A");
        status_changed(&mut ledger, dir.path(), "blocked");
        status_changed(&mut ledger, dir.path(), "working");
        status_changed(&mut ledger, dir.path(), "blocked");
        assert_eq!(reason_now(dir.path()), None);

        status_changed(&mut ledger, dir.path(), "working");
        note("permission: B");
        status_changed(&mut ledger, dir.path(), "blocked");
        assert_eq!(reason_now(dir.path()).as_deref(), Some("permission: B"));
    }

    #[test]
    fn a_reason_noted_longer_ago_than_the_grace_is_not_the_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let then = SystemTime::now();

        note_block_reason(&mailboxes, "lh-1", "permission: Bash ls", then).unwrap();
        record_blocked(&mailboxes, "lh-1", then + DIALOG_GRACE).unwrap();

        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
        assert_eq!(reason_now(dir.path()), None);
    }

    #[test]
    fn a_sighting_waits_for_a_reason_being_noted_and_takes_it() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let noting = mailboxes
            .marks()
            .hold("lh-1", BLOCK_REASON, Duration::from_secs(1))
            .unwrap();

        std::thread::scope(|s| {
            let sighting = s.spawn(|| record_blocked(&mailboxes, "lh-1", SystemTime::now()));
            std::thread::sleep(Duration::from_millis(100));
            let note = Entry::new(
                SystemTime::now(),
                Body::Blocked {
                    reason: Some("permission: Bash rm x".into()),
                },
            );
            noting
                .write(&serde_json::to_string(&note).unwrap())
                .unwrap();
            drop(noting);
            sighting.join().unwrap().unwrap();
        });

        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
        assert_eq!(
            reason_now(dir.path()).as_deref(),
            Some("permission: Bash rm x")
        );
    }

    #[test]
    fn a_block_seen_with_its_reason_is_recorded_carrying_it() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());

        assert!(
            record_blocked_with(&mailboxes, "lh-1", "at the dialog", SystemTime::now()).unwrap()
        );

        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
        assert_eq!(reason_now(dir.path()).as_deref(), Some("at the dialog"));
    }

    #[test]
    fn a_block_recorded_bare_long_ago_gets_the_reason_seen_with_it_appended() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let then = SystemTime::now() - Duration::from_secs(600);
        record_blocked(&mailboxes, "lh-1", then).unwrap();

        assert!(
            record_blocked_with(&mailboxes, "lh-1", "at the dialog", SystemTime::now()).unwrap()
        );

        assert_eq!(kinds(dir.path()), [r#""blocked""#, r#""blocked""#]);
        assert_eq!(reason_now(dir.path()).as_deref(), Some("at the dialog"));
    }

    #[test]
    fn a_block_seen_again_by_another_watch_adds_nothing_and_leaves_no_note_to_rewake() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let now = SystemTime::now();
        record_blocked(&mailboxes, "lh-1", now).unwrap();
        record_blocked_with(&mailboxes, "lh-1", "at the dialog", now).unwrap();

        let again = record_blocked_with(&mailboxes, "lh-1", "at the dialog", now).unwrap();
        let rearmed =
            record_blocked_at_start(&mailboxes, "lh-1", now + Duration::from_secs(3)).unwrap();

        assert!(!again);
        assert!(!rearmed);
        assert!(!block_noted(&mailboxes, "lh-1"));
        assert_eq!(kinds(dir.path()), [r#""blocked""#, r#""blocked""#]);
    }

    #[test]
    fn a_fresh_hook_reason_wins_over_the_reason_seen_with_the_block() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let now = SystemTime::now();
        note_block_reason(&mailboxes, "lh-1", "permission: Bash rm -rf x", now).unwrap();

        assert!(record_blocked_with(&mailboxes, "lh-1", "at the dialog", now).unwrap());

        assert_eq!(
            reason_now(dir.path()).as_deref(),
            Some("permission: Bash rm -rf x")
        );
        assert!(!block_noted(&mailboxes, "lh-1"));
    }

    #[test]
    fn a_stale_hook_note_gives_way_to_the_reason_seen_with_the_block() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let then = SystemTime::now() - Duration::from_secs(600);
        note_block_reason(&mailboxes, "lh-1", "permission: Bash ls", then).unwrap();

        assert!(
            record_blocked_with(&mailboxes, "lh-1", "at the dialog", SystemTime::now()).unwrap()
        );

        assert_eq!(reason_now(dir.path()).as_deref(), Some("at the dialog"));
        assert!(!block_noted(&mailboxes, "lh-1"));
    }

    #[test]
    fn an_unreadable_note_is_recorded_as_a_block_with_no_reason() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        fs::write(dir.path().join("lh-1.block-reason"), [0xff, 0xfe, 0x00]).unwrap();

        assert!(record_blocked(&mailboxes, "lh-1", SystemTime::now()).unwrap());

        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
        assert_eq!(reason_now(dir.path()), None);
    }

    #[test]
    fn a_note_that_cant_be_removed_still_records_its_block_once() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        fs::create_dir(dir.path().join("lh-1.block-reason")).unwrap();

        let first = record_blocked(&mailboxes, "lh-1", SystemTime::now());
        let again = record_blocked(&mailboxes, "lh-1", SystemTime::now());
        let at_start = record_blocked_at_start(&mailboxes, "lh-1", SystemTime::now());

        assert!(
            first.is_err_and(|e| format!("{e:#}").contains("couldn't remove its noted reason"))
        );
        assert!(!again.unwrap());
        assert!(!at_start.unwrap());
        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
    }

    #[test]
    fn a_note_older_than_the_recorded_block_is_not_recorded_again_at_a_watchs_start() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let then = SystemTime::now();
        let note = Entry::new(
            then,
            Body::Blocked {
                reason: Some("permission: Bash rm x".into()),
            },
        );
        fs::write(
            dir.path().join("lh-1.block-reason"),
            serde_json::to_string(&note).unwrap(),
        )
        .unwrap();
        mailboxes
            .marks()
            .create_new("lh-1", BLOCK_RECORDED)
            .unwrap();
        let recorded = Entry::new(then + Duration::from_secs(1), note.body.clone());
        mailboxes.append("lh-1", &recorded).unwrap();

        let at_start =
            record_blocked_at_start(&mailboxes, "lh-1", then + Duration::from_secs(60)).unwrap();

        assert!(!at_start);
        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
    }

    #[test]
    fn a_note_that_doesnt_parse_beside_a_recorded_block_is_not_recorded_at_a_watchs_start() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        record_blocked(&mailboxes, "lh-1", SystemTime::now()).unwrap();
        fs::write(dir.path().join("lh-1.block-reason"), "").unwrap();

        let at_start = record_blocked_at_start(&mailboxes, "lh-1", SystemTime::now()).unwrap();

        assert!(!at_start);
        assert_eq!(kinds(dir.path()), [r#""blocked""#]);
    }

    #[test]
    fn a_reason_noted_while_a_sighting_records_is_appended_to_its_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let sighting = mailboxes
            .marks()
            .hold("lh-1", BLOCK_REASON, Duration::from_secs(1))
            .unwrap();

        std::thread::scope(|s| {
            let hook = s.spawn(|| {
                note_block_reason(
                    &mailboxes,
                    "lh-1",
                    "permission: Bash rm x",
                    SystemTime::now(),
                )
            });
            std::thread::sleep(Duration::from_millis(100));
            mailboxes
                .marks()
                .create_new("lh-1", BLOCK_RECORDED)
                .unwrap();
            let bare = Entry::new(SystemTime::now(), Body::Blocked { reason: None });
            mailboxes.append("lh-1", &bare).unwrap();
            drop(sighting);
            hook.join().unwrap().unwrap();
        });

        assert_eq!(kinds(dir.path()), [r#""blocked""#, r#""blocked""#]);
        assert_eq!(
            reason_now(dir.path()).as_deref(),
            Some("permission: Bash rm x")
        );
        assert!(!block_noted(&mailboxes, "lh-1"));
    }

    #[test]
    fn a_reason_noted_just_after_herdr_saw_the_block_is_appended_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_in("w1:t1");

        status_changed(&mut ledger, dir.path(), "blocked");
        note_block_reason(
            &FileMailboxes::at(dir.path()),
            "lh-1",
            "permission: Bash rm x",
            SystemTime::now(),
        )
        .unwrap();

        assert_eq!(kinds(dir.path()), [r#""blocked""#, r#""blocked""#]);
        assert_eq!(
            reason_now(dir.path()).as_deref(),
            Some("permission: Bash rm x")
        );
    }

    /// `lh-1` here, and `lh-0` hosted on the laptop, recorded in the same
    /// pane, tab and socket, as pane ids and default sockets repeat across machines.
    fn lh_1_beside_a_laptop_member() -> MemLedger {
        let mut ledger = lh_1_in("w1:t1");
        let mut away = ledger.0["lh-1"].clone();
        away.name = "lh-0".into();
        away.host = Some("laptop".into());
        ledger.0.insert("lh-0".into(), away);
        ledger
    }

    fn hook(ledger: &mut MemLedger, dir: &Path, event: &str, json: &str) {
        event_hook(
            ledger,
            &FileMailboxes::at(dir),
            event,
            json,
            Some(Path::new(SOCKET)),
            SystemTime::now(),
            &no_shell,
        )
        .unwrap();
    }

    fn laptop_mailbox_untouched(dir: &Path) -> bool {
        !dir.join("lh-0/mailbox.jsonl").exists()
    }

    #[test]
    fn a_pane_closing_records_gone_for_the_member_here_not_one_hosted_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_beside_a_laptop_member();

        let closed = r#"{"event":"pane_closed","data":{"pane_id":"w1:p1"}}"#;
        hook(&mut ledger, dir.path(), "pane.closed", closed);

        assert_eq!(kinds(dir.path()), vec![r#""gone""#]);
        assert!(laptop_mailbox_untouched(dir.path()));
    }

    #[test]
    fn a_tab_closing_records_gone_for_the_member_here_not_one_hosted_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_beside_a_laptop_member();

        let closed = r#"{"event":"tab_closed","data":{"tab_id":"w1:t1","workspace_id":"w1"}}"#;
        hook(&mut ledger, dir.path(), "tab.closed", closed);

        assert_eq!(kinds(dir.path()), vec![r#""gone""#]);
        assert!(laptop_mailbox_untouched(dir.path()));
    }

    #[cfg(unix)]
    #[test]
    fn a_tab_or_workspace_closing_records_gone_on_another_spelling_of_this_herdrs_socket() {
        let run_dir = tempfile::tempdir().unwrap();
        let socket = run_dir.path().join("herdr.sock");
        fs::write(&socket, "").unwrap();
        std::os::unix::fs::symlink(run_dir.path(), run_dir.path().join("link")).unwrap();
        let mut ledger = lh_1_in("w1:t1");
        let mut socketless = ledger.0["lh-1"].clone();
        socketless.name = "lh-0".into();
        socketless.socket = None;
        ledger.0.insert("lh-0".into(), socketless);
        ledger.0.get_mut("lh-1").unwrap().socket = Some(run_dir.path().join("link/herdr.sock"));

        for (event, data) in [
            ("tab.closed", r#"{"tab_id":"w1:t1","workspace_id":"w1"}"#),
            ("workspace.closed", r#"{"workspace_id":"w1"}"#),
        ] {
            let dir = tempfile::tempdir().unwrap();
            event_hook(
                &mut ledger,
                &FileMailboxes::at(dir.path()),
                event,
                &format!(r#"{{"data":{data}}}"#),
                Some(&socket),
                SystemTime::now(),
                &no_shell,
            )
            .unwrap();

            assert_eq!(kinds(dir.path()), [r#""gone""#], "{event}");
            assert!(!dir.path().join("lh-0/mailbox.jsonl").exists(), "{event}");
        }
    }

    #[test]
    fn a_pane_move_follows_the_member_here_and_leaves_one_hosted_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = lh_1_beside_a_laptop_member();

        let moved = r#"{"event":"pane_moved","data":{"pane":{"pane_id":"w1:p1",
            "tab_id":"w1:t4","workspace_id":"w1"},"previous_pane_id":"w1:p1",
            "previous_tab_id":"w1:t1","previous_workspace_id":"w1"}}"#;
        hook(&mut ledger, dir.path(), "pane.moved", moved);

        assert_eq!(ledger.0["lh-1"].tab_id.as_deref(), Some("w1:t4"));
        assert_eq!(ledger.0["lh-0"].tab_id.as_deref(), Some("w1:t1"));
        assert!(laptop_mailbox_untouched(dir.path()));
    }
}
