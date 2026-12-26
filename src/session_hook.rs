//! `loopherd session-hook`: Claude's SessionStart hook. A member's Claude moves
//! to a new session on `/clear`, `/branch` or a resume; this keeps its ledger
//! entry pointing at it, so the stop hook still recognizes its stops.

use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use crate::continuation::{follow_recorded, live_for};
use crate::ledger::{Ledger, Process};
use crate::process::{self, Claim, Procs};

/// Where the hook runs: `$HERDR_PANE_ID`, `$HERDR_SOCKET_PATH` and the Claude
/// that fired it.
pub struct Pane<'a> {
    pub id: &'a str,
    pub socket: Option<&'a Path>,
    pub claude_pid: Option<u32>,
    /// The caller and its ancestors, which carry a moved member's old pane id.
    pub lineage: &'a [Process],
}

/// Points the member in `pane` at the session `input` starts; returns the
/// member's name if it did. Once the member's Claude process is known, its
/// session changes are adopted whatever the source and other processes' are
/// not, nor are any while the firing Claude can't be found; until then only
/// `clear` and `resume` are. A member recorded without a socket or on another
/// herdr's, one hosted on another machine, or a session another live
/// member owns, changes nothing.
/// Sessions are taken as `live_session` resolves them, and a recorded one
/// that resolves elsewhere is moved there first, unless `backgrounded` names
/// that one as running in the background.
pub fn session_hook(
    ledger: &mut dyn Ledger,
    procs: &dyn Procs,
    pane: &Pane,
    input: &[u8],
    live_session: &dyn Fn(&str) -> String,
    backgrounded: &dyn Fn(&str, &Path) -> Option<String>,
    warn: &mut dyn FnMut(String),
) -> Result<Option<String>> {
    let Some((source, session)) = parse(input) else {
        return Ok(None);
    };
    let Some(socket) = pane.socket else {
        return Ok(None);
    };
    let entries = ledger.entries()?;
    let here = ledger.host().map(str::to_owned);
    let live = || entries.values().filter(|e| !e.retired);
    let Some(member) = live().find(|e| {
        e.hosted_elsewhere(here.as_deref()).is_none()
            && e.is_own_pane(pane.id, pane.lineage)
            && e.socket.is_some()
            && e.on_herdr(Some(socket))
    }) else {
        return Ok(None);
    };
    let followed = follow_recorded(ledger, &entries, member, live_session, backgrounded)?;
    let member = followed.as_ref().unwrap_or(member);
    let session = live_for(&entries, member, &session, live_session, backgrounded);
    if live().any(|e| e.name != member.name && e.session_id.as_deref() == Some(session.as_str())) {
        return Ok(None);
    }
    let from_clear_or_resume = matches!(source.as_str(), "clear" | "resume");
    let adopt = match pane.claude_pid {
        Some(pid) if process::live(procs, member.process).is_some() => {
            if member.process.map(|p| p.pid) != Some(pid) {
                warn(format!(
                    "ignored a session start from process {pid} in {}'s pane; its process is {}",
                    member.name,
                    member.process.map_or(0, |p| p.pid)
                ));
                return Ok(None);
            }
            true
        }
        Some(pid) => match process::claim(ledger, procs, member, true, pid, Some(&session))? {
            Claim::Claimed => true,
            Claim::Nested => {
                warn(format!(
                    "ignored a session start from process {pid} in {}'s pane; it is not the pane's top-level Claude",
                    member.name
                ));
                return Ok(None);
            }
            Claim::Declined => from_clear_or_resume,
        },
        None if process::live(procs, member.process).is_some() => {
            warn(format!(
                "ignored a session start in {}'s pane from a Claude that can't be found; its process is {}",
                member.name,
                member.process.map_or(0, |p| p.pid)
            ));
            return Ok(None);
        }
        None => from_clear_or_resume,
    };
    if !adopt || member.session_id.as_deref() == Some(session.as_str()) {
        return Ok(adopt.then(|| member.name.clone()));
    }
    ledger.update(&member.name, &mut |record| {
        record.session_id = Some(session.clone());
        Ok(())
    })?;
    Ok(Some(member.name.clone()))
}

/// The source and session of a SessionStart hook's `input`.
pub fn parse(input: &[u8]) -> Option<(String, String)> {
    let input: Value = serde_json::from_slice(input).ok()?;
    let source = input.get("source")?.as_str()?;
    let session = input.get("session_id")?.as_str()?;
    (!session.is_empty()).then(|| (source.to_string(), session.to_string()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    #[cfg(unix)]
    use crate::ledger::FileLedger;
    use crate::ledger::{AgentRecord, MemLedger, Process};
    use crate::process::{CLAUDE, FakeProcs, PANE_SHELL};

    const SOCKET: &str = "/run/herdr/herdr.sock";

    fn member(name: &str, pane: &str, socket: Option<&str>, session: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: pane.into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some(session.into()),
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
            herd: None,
            shepherd: None,
            template: None,
            params: None,
            socket: socket.map(PathBuf::from),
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

    fn ledger(members: Vec<AgentRecord>) -> MemLedger {
        MemLedger(
            members.into_iter().map(|m| (m.name.clone(), m)).collect(),
            vec![],
        )
    }

    fn run(ledger: &mut dyn Ledger, socket: Option<&str>, input: &str) -> Option<String> {
        run_as(ledger, &FakeProcs::default(), None, socket, input)
    }

    fn run_as(
        ledger: &mut dyn Ledger,
        procs: &FakeProcs,
        claude_pid: Option<u32>,
        socket: Option<&str>,
        input: &str,
    ) -> Option<String> {
        let pane = Pane {
            id: "w1:p1",
            socket: socket.map(Path::new),
            claude_pid,
            lineage: &crate::process::lineage(procs, 30),
        };
        session_hook(
            ledger,
            procs,
            &pane,
            input.as_bytes(),
            &|s| s.to_string(),
            &|_, _| None,
            &mut |_| {},
        )
        .unwrap()
    }

    fn continued(session: &str) -> String {
        match session {
            "stub" => "live".into(),
            other => other.into(),
        }
    }

    fn run_continued(ledger: &mut MemLedger, input: &str) -> Option<String> {
        run_listed(ledger, input, &|_, _| None)
    }

    fn run_listed(
        ledger: &mut MemLedger,
        input: &str,
        backgrounded: &dyn Fn(&str, &Path) -> Option<String>,
    ) -> Option<String> {
        let pane = Pane {
            id: "w1:p1",
            socket: Some(Path::new(SOCKET)),
            claude_pid: None,
            lineage: &[],
        };
        let procs = FakeProcs::default();
        session_hook(
            ledger,
            &procs,
            &pane,
            input.as_bytes(),
            &continued,
            backgrounded,
            &mut |_| {},
        )
        .unwrap()
    }

    #[test]
    fn a_recorded_session_that_continued_is_moved_to_the_live_one_on_any_start() {
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "stub")]);
        run_continued(&mut l, &start("startup", "unrelated"));
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("live"));
    }

    #[test]
    fn a_continuation_into_a_background_session_is_not_followed_on_any_start() {
        let listed = |s: &str, _: &Path| (s == "live").then(|| "9dcf060f".to_string());
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "stub")]);
        run_listed(&mut l, &start("startup", "unrelated"), &listed);
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("stub"));

        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
        run_listed(&mut l, &start("resume", "stub"), &listed);
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("stub"));
    }

    #[test]
    fn resuming_a_continued_session_records_the_live_one() {
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
        assert_eq!(
            run_continued(&mut l, &start("resume", "stub")).as_deref(),
            Some("lh-1")
        );
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("live"));
    }

    #[test]
    fn a_member_already_moved_to_its_live_session_keeps_it_when_a_start_reports_the_stub() {
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "live")]);
        assert_eq!(
            run_continued(&mut l, &start("resume", "stub")).as_deref(),
            Some("lh-1")
        );
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("live"));
    }

    #[test]
    fn resuming_a_session_whose_continuation_another_member_owns_keeps_it() {
        let mut l = ledger(vec![
            member("lh-1", "w1:p1", Some(SOCKET), "stub"),
            member("lh-2", "w1:p2", Some(SOCKET), "live"),
        ]);
        assert_eq!(
            run_continued(&mut l, &start("resume", "stub")).as_deref(),
            Some("lh-1")
        );
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("stub"));
    }

    #[test]
    fn a_continued_session_another_live_member_owns_is_not_followed() {
        let mut l = ledger(vec![
            member("lh-1", "w1:p1", Some(SOCKET), "stub"),
            member("lh-2", "w1:p2", Some(SOCKET), "live"),
        ]);
        run_continued(&mut l, &start("startup", "unrelated"));
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("stub"));
    }

    fn start(source: &str, session: &str) -> String {
        format!(
            r#"{{"hook_event_name":"SessionStart","source":"{source}","session_id":"{session}"}}"#
        )
    }

    fn session_of(ledger: &MemLedger, name: &str) -> Option<String> {
        ledger.0[name].session_id.clone()
    }

    #[test]
    fn a_member_moved_to_another_workspace_adopts_its_new_session_by_its_own_pane() {
        let mut ledger = ledger(vec![moved_from_w1_p1()]);

        let named = run_as(
            &mut ledger,
            &FakeProcs::pane(),
            None,
            Some(SOCKET),
            &start("clear", "new"),
        );

        assert_eq!(named.as_deref(), Some("lh-1"));
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("new"));
    }

    #[test]
    fn a_stranger_in_a_pane_that_took_a_moved_members_old_id_after_a_restart_is_not_adopted() {
        let mut ledger = ledger(vec![moved_from_w1_p1()]);

        let named = run_as(
            &mut ledger,
            &FakeProcs::restarted_pane(),
            Some(30),
            Some(SOCKET),
            &start("clear", "theirs"),
        );

        assert_eq!(named, None);
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("old"));
        assert_eq!(ledger.0["lh-1"].process, None);
    }

    fn moved_from_w1_p1() -> AgentRecord {
        let mut moved = member("lh-1", "w3:p2", Some(SOCKET), "old");
        moved.env_pane_id = Some("w1:p1".into());
        moved.env_pane_shell = Some(PANE_SHELL);
        moved
    }

    #[test]
    fn clear_and_resume_adopt_the_new_session() {
        for source in ["clear", "resume"] {
            let mut ledger = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
            let who = run(&mut ledger, Some(SOCKET), &start(source, "new"));
            assert_eq!(who.as_deref(), Some("lh-1"), "{source}");
            assert_eq!(
                session_of(&ledger, "lh-1").as_deref(),
                Some("new"),
                "{source}"
            );
        }
    }

    #[test]
    fn startup_and_compact_change_nothing() {
        for source in ["startup", "compact", "other"] {
            let mut ledger = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
            assert_eq!(run(&mut ledger, Some(SOCKET), &start(source, "new")), None);
            assert_eq!(
                session_of(&ledger, "lh-1").as_deref(),
                Some("old"),
                "{source}"
            );
        }
    }

    #[test]
    fn unusable_input_changes_nothing() {
        for input in [
            "not json",
            "{}",
            r#"{"source":"clear"}"#,
            r#"{"source":"clear","session_id":""}"#,
        ] {
            let mut ledger = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
            assert_eq!(run(&mut ledger, Some(SOCKET), input), None, "{input}");
            assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("old"));
        }
    }

    #[test]
    fn a_socketless_entry_or_another_herdr_is_not_adopted() {
        let mut ledger = ledger(vec![member("lh-1", "w1:p1", None, "old")]);
        assert_eq!(run(&mut ledger, Some(SOCKET), &start("clear", "new")), None);
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("old"));

        let mut ledger = self::ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
        assert_eq!(
            run(&mut ledger, Some("/run/other.sock"), &start("clear", "new")),
            None
        );
        assert_eq!(run(&mut ledger, None, &start("clear", "new")), None);
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("old"));
    }

    #[cfg(unix)]
    #[test]
    fn a_member_on_another_spelling_of_this_herdrs_socket_is_adopted() {
        let run_dir = tempfile::tempdir().unwrap();
        let socket = run_dir.path().join("herdr.sock");
        std::fs::write(&socket, "").unwrap();
        std::os::unix::fs::symlink(run_dir.path(), run_dir.path().join("link")).unwrap();
        let linked = run_dir.path().join("link/herdr.sock");
        let mut ledger = ledger(vec![
            member("aaa-socketless", "w1:p1", None, "other"),
            member("lh-1", "w1:p1", linked.to_str(), "old"),
        ]);

        let adopted = run(&mut ledger, socket.to_str(), &start("clear", "new"));

        assert_eq!(adopted.as_deref(), Some("lh-1"));
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("new"));
        assert_eq!(
            session_of(&ledger, "aaa-socketless").as_deref(),
            Some("other")
        );
    }

    #[test]
    fn a_session_another_live_member_owns_is_not_adopted() {
        let mut ledger = ledger(vec![
            member("lh-1", "w1:p1", Some(SOCKET), "old"),
            member("lh-2", "w1:p2", Some(SOCKET), "theirs"),
        ]);
        assert_eq!(
            run(&mut ledger, Some(SOCKET), &start("resume", "theirs")),
            None
        );
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("old"));
    }

    #[test]
    fn a_session_only_a_retired_member_had_can_be_adopted() {
        let mut gone = member("lh-2", "w1:p2", Some(SOCKET), "theirs");
        gone.retired = true;
        let mut ledger = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old"), gone]);
        assert!(run(&mut ledger, Some(SOCKET), &start("resume", "theirs")).is_some());
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("theirs"));
    }

    #[test]
    fn a_retired_member_or_an_unknown_pane_is_not_adopted() {
        let mut retired = member("lh-1", "w1:p1", Some(SOCKET), "old");
        retired.retired = true;
        let mut ledger = ledger(vec![retired, member("lh-3", "w1:p3", Some(SOCKET), "x")]);
        assert_eq!(run(&mut ledger, Some(SOCKET), &start("clear", "new")), None);
        assert_eq!(session_of(&ledger, "lh-1").as_deref(), Some("old"));
    }

    #[test]
    fn a_member_hosted_elsewhere_in_the_same_pane_and_socket_is_not_adopted() {
        let mut away = member("aaa-away", "w1:p1", Some(SOCKET), "old");
        away.host = Some("laptop".into());
        let mut ledger = ledger(vec![away, member("zzz-here", "w1:p1", Some(SOCKET), "x")]);
        assert_eq!(
            run(&mut ledger, Some(SOCKET), &start("clear", "new")).as_deref(),
            Some("zzz-here")
        );
        assert_eq!(session_of(&ledger, "aaa-away").as_deref(), Some("old"));
    }

    fn claimed(mut m: AgentRecord, pid: u32, start: u64) -> AgentRecord {
        m.process = Some(Process { pid, start });
        m
    }

    fn two_claudes() -> FakeProcs {
        let mut p = FakeProcs::pane();
        p.add(40, "/bin/sh", 30, 400);
        p.add(50, CLAUDE, 40, 500);
        p
    }

    #[test]
    fn the_top_level_member_claims_its_process_and_keeps_its_session() {
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "s1")]);
        let who = run_as(
            &mut l,
            &two_claudes(),
            Some(30),
            Some(SOCKET),
            &start("startup", "s1"),
        );
        assert_eq!(who.as_deref(), Some("lh-1"));
        assert_eq!(
            l.0["lh-1"].process,
            Some(Process {
                pid: 30,
                start: 300
            })
        );
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("s1"));
    }

    #[test]
    fn a_member_without_a_session_claims_and_takes_the_hooks() {
        let mut m = member("lh-1", "w1:p1", Some(SOCKET), "x");
        m.session_id = None;
        let mut l = ledger(vec![m]);
        run_as(
            &mut l,
            &two_claudes(),
            Some(30),
            Some(SOCKET),
            &start("startup", "s1"),
        );
        assert_eq!(
            l.0["lh-1"].process,
            Some(Process {
                pid: 30,
                start: 300
            })
        );
        assert_eq!(session_of(&l, "lh-1").as_deref(), Some("s1"));
    }

    #[test]
    fn a_nested_claude_a_socket_mismatch_and_a_session_mismatch_do_not_claim() {
        let procs = two_claudes();
        let cases = [
            (50, Some(SOCKET), Some(SOCKET), "s1"),
            (30, Some(SOCKET), Some("/run/other.sock"), "s1"),
            (30, Some(SOCKET), None, "s1"),
            (30, Some(SOCKET), Some(SOCKET), "unrelated"),
        ];
        for (pid, recorded, hook, session) in cases {
            let mut l = ledger(vec![member("lh-1", "w1:p1", recorded, "s1")]);
            run_as(&mut l, &procs, Some(pid), hook, &start("startup", session));
            assert_eq!(l.0["lh-1"].process, None, "{pid} {hook:?} {session}");
        }
    }

    #[test]
    fn a_socketless_entry_is_never_claimed() {
        let mut l = ledger(vec![member("lh-1", "w1:p1", None, "s1")]);
        run_as(
            &mut l,
            &two_claudes(),
            Some(30),
            Some(SOCKET),
            &start("startup", "s1"),
        );
        assert_eq!(l.0["lh-1"].process, None);
    }

    #[test]
    fn a_dead_recorded_process_is_reclaimed() {
        let mut l = ledger(vec![claimed(
            member("lh-1", "w1:p1", Some(SOCKET), "s1"),
            30,
            299,
        )]);
        run_as(
            &mut l,
            &two_claudes(),
            Some(30),
            Some(SOCKET),
            &start("resume", "s1"),
        );
        assert_eq!(
            l.0["lh-1"].process,
            Some(Process {
                pid: 30,
                start: 300
            })
        );
    }

    #[test]
    fn a_fork_from_the_members_process_is_adopted() {
        for source in ["fork", "startup", "clear", "resume"] {
            let mut l = ledger(vec![claimed(
                member("lh-1", "w1:p1", Some(SOCKET), "old"),
                30,
                300,
            )]);
            let who = run_as(
                &mut l,
                &two_claudes(),
                Some(30),
                Some(SOCKET),
                &start(source, "new"),
            );
            assert_eq!(who.as_deref(), Some("lh-1"), "{source}");
            assert_eq!(session_of(&l, "lh-1").as_deref(), Some("new"), "{source}");
        }
    }

    #[test]
    fn a_fork_or_resume_from_another_process_is_not_adopted() {
        for source in ["fork", "resume", "clear", "startup"] {
            let mut l = ledger(vec![claimed(
                member("lh-1", "w1:p1", Some(SOCKET), "old"),
                30,
                300,
            )]);
            let who = run_as(
                &mut l,
                &two_claudes(),
                Some(50),
                Some(SOCKET),
                &start(source, "new"),
            );
            assert_eq!(who, None, "{source}");
            assert_eq!(session_of(&l, "lh-1").as_deref(), Some("old"), "{source}");
        }
    }

    #[test]
    fn a_nested_clear_or_resume_is_not_adopted_by_an_unclaimed_member() {
        for source in ["clear", "resume", "fork"] {
            let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
            let who = run_as(
                &mut l,
                &two_claudes(),
                Some(50),
                Some(SOCKET),
                &start(source, "new"),
            );
            assert_eq!(who, None, "{source}");
            assert_eq!(session_of(&l, "lh-1").as_deref(), Some("old"), "{source}");
            assert_eq!(l.0["lh-1"].process, None);
        }
    }

    #[test]
    fn a_nested_claude_reparented_to_init_does_not_claim() {
        let mut procs = FakeProcs::pane();
        procs.add(60, CLAUDE, 1, 600);
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "s1")]);
        run_as(
            &mut l,
            &procs,
            Some(60),
            Some(SOCKET),
            &start("resume", "s1"),
        );
        assert_eq!(l.0["lh-1"].process, None);
    }

    #[test]
    fn a_dropped_session_start_says_why() {
        let procs = two_claudes();
        let pane = Pane {
            id: "w1:p1",
            socket: Some(Path::new(SOCKET)),
            claude_pid: Some(50),
            lineage: &[],
        };
        let mut l = ledger(vec![claimed(
            member("lh-1", "w1:p1", Some(SOCKET), "s"),
            30,
            300,
        )]);
        let mut said = vec![];
        session_hook(
            &mut l,
            &procs,
            &pane,
            start("fork", "n").as_bytes(),
            &|s| s.to_string(),
            &|_, _| None,
            &mut |w| said.push(w),
        )
        .unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("process 50") && said[0].contains("lh-1"));
    }

    #[test]
    fn a_fork_without_claude_pid_is_not_adopted() {
        let mut l = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
        assert_eq!(run(&mut l, Some(SOCKET), &start("fork", "new")), None);
    }

    #[test]
    fn a_nested_resume_of_the_members_own_session_is_not_a_change() {
        let mut l = ledger(vec![claimed(
            member("lh-1", "w1:p1", Some(SOCKET), "s1"),
            30,
            300,
        )]);
        let who = run_as(
            &mut l,
            &two_claudes(),
            Some(50),
            Some(SOCKET),
            &start("resume", "s1"),
        );
        assert_eq!(who, None);
    }

    /// The hook `hook` under `procs`, with `$CLAUDE_PID` set to `env`: what
    /// it named and what it said.
    fn fire(
        l: &mut MemLedger,
        procs: &FakeProcs,
        env: Option<&str>,
        hook: u32,
        source: &str,
    ) -> (Option<String>, Vec<String>) {
        let pane = Pane {
            id: "w1:p1",
            socket: Some(Path::new(SOCKET)),
            claude_pid: process::claude_pid(procs, env, hook),
            lineage: &crate::process::lineage(procs, hook),
        };
        let mut said = vec![];
        let who = session_hook(
            l,
            procs,
            &pane,
            start(source, "new").as_bytes(),
            &|s| s.to_string(),
            &|_, _| None,
            &mut |w| said.push(w),
        )
        .unwrap();
        (who, said)
    }

    fn live_member() -> MemLedger {
        ledger(vec![claimed(
            member("lh-1", "w1:p1", Some(SOCKET), "old"),
            30,
            300,
        )])
    }

    /// [`FakeProcs::pane`] with a hook under the pane's shell, no Claude above it.
    fn no_claude_above_hook() -> FakeProcs {
        let mut p = FakeProcs::pane();
        p.add(25, "/bin/sh", 20, 250);
        p.add(26, "/usr/bin/loopherd", 25, 260);
        p
    }

    #[test]
    fn a_daemon_hosted_claude_never_moves_a_live_members_session() {
        for source in ["resume", "clear"] {
            for env in [None, Some("30"), Some("99")] {
                let mut l = live_member();
                let (who, said) = fire(&mut l, &FakeProcs::daemon_hosted(), env, 56, source);
                assert_eq!(who, None, "{source} {env:?}");
                assert_eq!(session_of(&l, "lh-1").as_deref(), Some("old"));
                assert_eq!(said.len(), 1, "{said:?}");
                assert!(said[0].contains("lh-1") && said[0].contains("process 50"));
            }
        }
    }

    #[test]
    fn with_a_live_process_and_no_firing_claude_no_source_moves_the_session() {
        for source in ["startup", "resume", "clear", "fork", "compact"] {
            let mut l = live_member();
            let (who, said) = fire(&mut l, &no_claude_above_hook(), None, 26, source);
            assert_eq!(who, None, "{source}");
            assert_eq!(session_of(&l, "lh-1").as_deref(), Some("old"), "{source}");
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(
                said[0].contains("lh-1") && said[0].contains("its process is 30"),
                "{said:?}"
            );
        }
    }

    #[test]
    fn with_no_live_process_and_no_firing_claude_a_clear_or_resume_is_adopted() {
        for source in ["clear", "resume"] {
            let mut gone = ledger(vec![claimed(
                member("lh-1", "w1:p1", Some(SOCKET), "old"),
                30,
                299,
            )]);
            let mut never = ledger(vec![member("lh-1", "w1:p1", Some(SOCKET), "old")]);
            for l in [&mut gone, &mut never] {
                let (who, _) = fire(l, &no_claude_above_hook(), None, 26, source);
                assert_eq!(who.as_deref(), Some("lh-1"), "{source}");
                assert_eq!(session_of(l, "lh-1").as_deref(), Some("new"), "{source}");
            }
        }
    }

    #[test]
    fn the_members_own_clear_is_adopted_with_or_without_claude_pid() {
        let mut procs = FakeProcs::pane();
        procs.add(35, "/bin/sh", 30, 350);
        procs.add(36, "/usr/bin/loopherd", 35, 360);
        for env in [None, Some("30")] {
            let mut l = live_member();
            let (who, said) = fire(&mut l, &procs, env, 36, "clear");
            assert_eq!(who.as_deref(), Some("lh-1"), "{env:?}");
            assert_eq!(session_of(&l, "lh-1").as_deref(), Some("new"), "{env:?}");
            assert!(said.is_empty(), "{said:?}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn the_update_keeps_a_write_made_between_the_read_and_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut file = FileLedger::new(path.clone());
        file.record(member("lh-1", "w1:p1", Some(SOCKET), "old"))
            .unwrap();

        struct RetiresAfterRead(FileLedger, FileLedger);
        impl Ledger for RetiresAfterRead {
            fn entries(&self) -> anyhow::Result<std::collections::BTreeMap<String, AgentRecord>> {
                let read = self.0.entries()?;
                let mut other = FileLedger::new(self.1.path().to_path_buf());
                other.update("lh-1", &mut |r| {
                    r.retired = true;
                    Ok(())
                })?;
                Ok(read)
            }
            fn record(&mut self, record: AgentRecord) -> anyhow::Result<()> {
                self.0.record(record)
            }
            fn update(
                &mut self,
                name: &str,
                change: &mut dyn FnMut(&mut AgentRecord) -> anyhow::Result<()>,
            ) -> anyhow::Result<AgentRecord> {
                self.0.update(name, change)
            }
            fn remove_herd(
                &mut self,
                _: &str,
                _: &mut dyn FnMut(&[String]) -> anyhow::Result<()>,
            ) -> anyhow::Result<crate::ledger::RemovedHerd> {
                unreachable!()
            }
            fn started(
                &mut self,
                mailboxes: &dyn crate::report::Mailboxes,
                name: &str,
                at: std::time::SystemTime,
                resumed: bool,
            ) -> anyhow::Result<Option<String>> {
                self.0.started(mailboxes, name, at, resumed)
            }
        }

        let mut racing =
            RetiresAfterRead(FileLedger::new(path.clone()), FileLedger::new(path.clone()));
        assert!(run(&mut racing, Some(SOCKET), &start("clear", "new")).is_some());

        let saved = FileLedger::new(path).entries().unwrap()["lh-1"].clone();
        assert!(saved.retired, "the concurrent retire was overwritten");
        assert_eq!(saved.session_id.as_deref(), Some("new"));
    }
}
