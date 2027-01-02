//! `loopherd gate` through a real broker process, whose own environment its
//! gate commands must not inherit. Unix only: it needs a lead's broker,
//! which Windows refuses.

#![cfg(unix)]

mod brokers;
mod fakes;
mod no_herdr;

use brokers::{Broker, leashed};
use fakes::executable;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SOCKET: &str = "/run/herdr-test.sock";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().into()
}

/// A clone of a bare origin whose `feat/x` holds a commit on top of `main`; that commit's sha.
fn repo_with_pushed_branch(root: &Path) -> (std::path::PathBuf, String) {
    let origin = root.join("origin.git");
    let repo = root.join("repo");
    git(
        root,
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        root,
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    git(&repo, &["checkout", "--quiet", "-b", "main"]);
    git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "base"]);
    git(&repo, &["push", "--quiet", "origin", "main"]);
    git(&repo, &["remote", "set-head", "origin", "main"]);
    git(&repo, &["checkout", "--quiet", "-b", "feat/x"]);
    git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "pr"]);
    git(&repo, &["push", "--quiet", "origin", "feat/x"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "--quiet", "main"]);
    (repo, sha)
}

/// lead-k leads herd k, whose repo has a pushed branch to gate.
struct World {
    root: tempfile::TempDir,
    sha: String,
}

impl World {
    fn new(gate: &str) -> World {
        let root = tempfile::tempdir().unwrap();
        let (repo, sha) = repo_with_pushed_branch(root.path());
        let world = World { root, sha };
        fs::create_dir_all(world.config().join("herds")).unwrap();
        fs::write(
            world.config().join("herds/k.toml"),
            format!("repo = {repo:?}\n[lead]\nprompt = \"go\"\ngate = [{gate:?}]\n"),
        )
        .unwrap();
        fs::create_dir_all(world.root.path().join("state/loopherd")).unwrap();
        world.write_ledger(false);
        let bin = world.root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        executable(
            &bin.join("herdr"),
            "#!/bin/sh\n[ \"$1 $2\" = 'agent list' ] && echo '{\"result\": {\"agents\": \
             [{\"name\": \"lead-k\", \"pane_id\": \"w1:p1\", \"tab_id\": \"w1:t1\", \"agent_status\": \"idle\"}]}}'\n",
        );
        world
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn write_ledger(&self, retired: bool) {
        fs::write(
            self.root.path().join("state/loopherd/ledger.json"),
            format!(
                r#"{{"lead-k": {{"name": "lead-k", "pane_id": "w1:p1", "session_id": null,
                "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
                "prompt_sent": true, "created": "2026-11-01T00:00:00Z",
                "socket": "{SOCKET}", "herd": "k", "role": "lead", "retired": {retired}}}}}"#
            ),
        )
        .unwrap();
    }

    fn loopherd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        cmd.env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("PATH", fakes::path_with([self.root.path().join("bin")]))
            .env("HERDR_SOCKET_PATH", SOCKET)
            .env_remove("HERDR_PANE_ID")
            .env_remove("CLAUDE_PID")
            .env_remove("LOOPHERD_BROKER_OF");
        cmd
    }

    fn broker_from(&self, dir: &Path) -> Broker {
        let mut loopherd = self.loopherd();
        loopherd.current_dir(dir);
        Broker::start(loopherd, &self.config(), "lead-k", "k")
    }

    fn assert_gate_passes(&self) {
        let gated = self
            .loopherd()
            .env("HERDR_PANE_ID", "w1:p1")
            .args(["gate", &self.sha])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&gated.stdout);
        assert!(gated.status.success(), "{gated:?}");
        assert!(
            out.starts_with(&format!("gate {} merged with origin/main ", self.sha)),
            "{out}"
        );
        assert!(out.trim_end().ends_with(": pass"), "{out}");
    }
}

#[test]
fn a_gate_s_commands_run_without_the_broker_s_identity() {
    let world = World::new(
        r#"test -z "$LOOPHERD_BROKER_OF" || { echo inherited $LOOPHERD_BROKER_OF; exit 1; }"#,
    );
    let _broker = world.broker_from(world.root.path());

    world.assert_gate_passes();
}

#[test]
fn a_gate_keeps_its_own_log_out_of_the_temp_dir() {
    let world = World::new(r#"case "$LOOPHERD_AFTER_MERGE_LOG" in "$TMPDIR"/*) exit 1 ;; esac"#);
    let temp = tempfile::tempdir().unwrap();
    let mut loopherd = world.loopherd();
    loopherd.env("TMPDIR", temp.path());
    let _broker = Broker::start(loopherd, &world.config(), "lead-k", "k");

    world.assert_gate_passes();
}

#[test]
fn a_broker_still_gates_once_the_dir_it_was_started_from_is_deleted() {
    let world = World::new("true");
    let callers = tempfile::tempdir().unwrap();
    let _broker = world.broker_from(callers.path());

    callers.close().unwrap();

    world.assert_gate_passes();
}

#[test]
fn a_broker_that_broker_restart_starts_still_gates_once_the_callers_dir_is_deleted() {
    let world = World::new("true");
    drop(world.broker_from(world.root.path()));
    let callers = tempfile::tempdir().unwrap();
    let restarted = leashed(&mut world.loopherd())
        .current_dir(callers.path())
        .args(["broker-restart", "lead-k"])
        .output()
        .unwrap();
    assert!(restarted.status.success(), "{restarted:?}");

    callers.close().unwrap();

    world.assert_gate_passes();
    world.write_ledger(true);
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn a_broker_runs_in_its_herds_repo_or_the_home_while_that_is_missing() {
    let world = World::new("true");
    let repo = world.root.path().join("repo").canonicalize().unwrap();
    let home = tempfile::tempdir().unwrap();
    let callers = tempfile::tempdir().unwrap();
    let cwd_of_a_new_broker = || {
        let mut loopherd = world.loopherd();
        loopherd
            .env("HOME", home.path())
            .current_dir(callers.path());
        let broker = Broker::start(loopherd, &world.config(), "lead-k", "k");
        fs::read_link(format!("/proc/{}/cwd", broker.pid())).unwrap()
    };

    assert_eq!(cwd_of_a_new_broker(), repo);

    fs::remove_dir_all(&repo).unwrap();
    assert_eq!(cwd_of_a_new_broker(), home.path().canonicalize().unwrap());
}

#[test]
fn a_broker_started_with_relative_dirs_still_serves_its_lead() {
    let world = World::new("true");
    drop(world.broker_from(world.root.path()));

    let restarted = leashed(&mut world.loopherd())
        .current_dir(world.root.path())
        .env("LOOPHERD_CONFIG_DIR", "config")
        .env("XDG_STATE_HOME", "state")
        .env("CLAUDE_CONFIG_DIR", "claude")
        .args(["broker-restart", "lead-k"])
        .output()
        .unwrap();
    assert!(restarted.status.success(), "{restarted:?}");

    world.assert_gate_passes();
    world.write_ledger(true);
}
