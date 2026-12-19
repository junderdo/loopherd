//! `loopherd permission-hook`: Claude's PermissionRequest hook. A member's
//! Claude about to ask for a tool's permission is about to block on that
//! dialog, so the block herdr then sees is recorded naming the tool and what
//! it would run.

use std::time::SystemTime;

use anyhow::Result;
use serde_json::Value;

use crate::ledger::Ledger;
use crate::notify;
use crate::pane_event::note_block_reason;
use crate::report::{Mailboxes, member_of_own_pane};
use crate::subagent_hook::Pane;

/// Notes the permission request `input` describes as the reason for the next
/// block of the member in `pane`; returns the member's name if it did.
pub fn permission_hook(
    ledger: &dyn Ledger,
    mailboxes: &dyn Mailboxes,
    pane: &Pane,
    input: &[u8],
    now: SystemTime,
) -> Result<Option<String>> {
    let Some(reason) = reason(input) else {
        return Ok(None);
    };
    let entries = ledger.entries()?;
    let Some(member) =
        member_of_own_pane(&entries, pane.id, pane.lineage, pane.socket, ledger.host())
    else {
        return Ok(None);
    };
    note_block_reason(mailboxes, &member.name, &reason, now)?;
    Ok(Some(member.name.clone()))
}

/// `permission: Bash rm -rf build`: the tool and what it would act on, cut to
/// one line and redacted as a notification's text is.
fn reason(input: &[u8]) -> Option<String> {
    let input: Value = serde_json::from_slice(input).ok()?;
    if input.get("hook_event_name")?.as_str()? != "PermissionRequest" {
        return None;
    }
    let tool = input.get("tool_name")?.as_str()?;
    let args = &input["tool_input"];
    let target = ["command", "file_path", "notebook_path", "url", "pattern"]
        .iter()
        .find_map(|key| args.get(key)?.as_str());
    Some(notify::summary(&match target {
        Some(target) => format!("permission: {tool} {target}"),
        None => format!("permission: {tool}"),
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::path::Path;
    use std::time::Duration;

    use super::*;
    use crate::ledger::{AgentRecord, MemLedger};
    use crate::report::Body;

    const SOCKET: &str = "/run/herdr/herdr.sock";

    fn ledger(name: &str, pane: &str) -> MemLedger {
        let record: AgentRecord = serde_json::from_value(serde_json::json!({
            "name": name, "pane_id": pane, "session_id": "s1", "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-11-01T00:00:00Z", "socket": SOCKET,
        }))
        .unwrap();
        MemLedger([(name.to_string(), record)].into(), vec![])
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_000_000 + secs)
    }

    fn request(tool: &str, tool_input: serde_json::Value) -> Vec<u8> {
        serde_json::json!({
            "session_id": "s1",
            "transcript_path": "/home/u/.claude/projects/-r/s1.jsonl",
            "cwd": "/r",
            "permission_mode": "default",
            "hook_event_name": "PermissionRequest",
            "tool_name": tool,
            "tool_input": tool_input,
        })
        .to_string()
        .into_bytes()
    }

    fn run(ledger: &MemLedger, dir: &Path, pane: &str, input: &[u8]) -> Option<String> {
        let pane = Pane {
            id: pane,
            socket: Some(Path::new(SOCKET)),
            lineage: &[],
        };
        permission_hook(ledger, &FileMailboxes::at(dir), &pane, input, at(0)).unwrap()
    }

    fn reasons(dir: &Path, name: &str) -> Vec<Option<String>> {
        FileMailboxes::at(dir)
            .history(name)
            .unwrap()
            .0
            .into_iter()
            .filter_map(|e| match e.body {
                Body::Blocked { reason } => Some(reason),
                _ => None,
            })
            .collect()
    }

    fn sighted(dir: &Path) -> bool {
        crate::pane_event::record_blocked(&FileMailboxes::at(dir), "lh-1", at(1)).unwrap()
    }

    #[test]
    fn a_bash_permission_request_gives_the_block_herdr_sees_next_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger("lh-1", "w1:p1");
        let input = request(
            "Bash",
            serde_json::json!({"command": "rm \"$S\"/wt/.claude/settings.local.json", "description": "Remove"}),
        );

        assert_eq!(
            run(&ledger, dir.path(), "w1:p1", &input).as_deref(),
            Some("lh-1")
        );
        assert!(sighted(dir.path()));

        assert_eq!(
            reasons(dir.path(), "lh-1"),
            [Some(
                "permission: Bash rm \"$S\"/wt/.claude/settings.local.json".to_string()
            )]
        );
    }

    #[test]
    fn a_permission_request_herdr_never_sees_block_records_no_block() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger("lh-1", "w1:p1");
        let input = request("Bash", serde_json::json!({"command": "ls"}));

        run(&ledger, dir.path(), "w1:p1", &input);

        assert!(reasons(dir.path(), "lh-1").is_empty());
    }

    #[test]
    fn the_reason_is_one_redacted_line() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger("lh-1", "w1:p1");
        let input = request(
            "Bash",
            serde_json::json!({"command": "curl -H 'Authorization: Bearer ghp_abcdefghijklmnop0123456789' x\nsecond line"}),
        );

        run(&ledger, dir.path(), "w1:p1", &input);
        sighted(dir.path());

        let reasons = reasons(dir.path(), "lh-1");
        assert_eq!(reasons.len(), 1);
        let reason = reasons[0].as_deref().unwrap();
        assert!(reason.starts_with("permission: Bash curl -H"), "{reason}");
        assert!(!reason.contains("ghp_"), "{reason}");
        assert!(!reason.contains("second line"), "{reason}");
    }

    #[test]
    fn a_request_outside_a_members_pane_or_of_another_event_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger("lh-1", "w1:p1");
        let bash = request("Bash", serde_json::json!({"command": "ls"}));
        let mut other: serde_json::Value = serde_json::from_slice(&bash).unwrap();
        other["hook_event_name"] = "PreToolUse".into();

        assert_eq!(run(&ledger, dir.path(), "w1:p9", &bash), None);
        assert_eq!(
            run(&ledger, dir.path(), "w1:p1", other.to_string().as_bytes()),
            None
        );
        assert!(reasons(dir.path(), "lh-1").is_empty());
    }
}
