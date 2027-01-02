//! A lead's `status` and `read` through its broker, and the shepherd's `read`,
//! with a stub `herdr` on PATH that logs each call. The lead's own PATH has
//! no `herdr`, so only its broker can reach one. Also the broker's own
//! lifetime: one per lead, and none past its leash.

mod brokers;
mod fakes;
mod no_herdr;

use brokers::{Broker, LEASH_ENV, assert_stopped_promptly};
use fakes::{executable, own_start, path_with, sh_path};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const SOCKET: &str = "/run/herdr-test.sock";

struct World {
    root: tempfile::TempDir,
    broker: Broker,
}

impl World {
    /// lead-k leads herd k from w1:p1 with lh-1 in w1:p2; lh-9 works in herd g.
    fn new() -> World {
        World::with_herdr_on(Started::Path, None, |_| {})
    }

    /// As [`World::new`], with the broker leashed to `pid`, not this test.
    fn leashed_to(pid: u32) -> World {
        World::with_herdr_on(Started::Path, Some(pid), |_| {})
    }

    /// As [`World::new`], with the stub herdr's dir on the broker's PATH where
    /// `on` says, the broker leashed to `leash` if given, and `before` run on
    /// the state dir before the broker starts.
    fn with_herdr_on(on: Started, leash: Option<u32>, before: impl FnOnce(&Path)) -> World {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state/loopherd");
        fs::create_dir_all(&state).unwrap();
        let entry = |name: &str, pane: &str, herd: &str, role: &str| {
            format!(
                r#""{name}": {{"name": "{name}", "pane_id": "{pane}", "session_id": null,
                "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
                "prompt_sent": true, "created": "2026-11-01T00:00:00Z",
                "socket": "{SOCKET}", "herd": "{herd}", "role": {role}}}"#
            )
        };
        let ledger = [
            entry("lead-k", "w1:p1", "k", r#""lead""#),
            entry("lh-1", "w1:p2", "k", "null"),
            entry("lh-9", "w1:p3", "g", "null"),
        ];
        fs::write(
            state.join("ledger.json"),
            format!("{{{}}}", ledger.join(", ")),
        )
        .unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let agent = |name: &str, pane: &str| {
            format!(
                r#"{{"name": "{name}", "pane_id": "{pane}", "tab_id": "w1:t1", "agent_status": "idle"}}"#
            )
        };
        let agents = [
            agent("lead-k", "w1:p1"),
            agent("lh-1", "w1:p2"),
            agent("lh-9", "w1:p3"),
        ];
        executable(
            &bin.join("herdr"),
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\ncase \"$1 $2\" in\n\
                 'agent list') echo '{{\"result\": {{\"agents\": [{}]}}}}' ;;\n\
                 'agent read') printf 'one\\ntwo\\n' ;;\nesac\n",
                sh_path(&root.path().join("calls")),
                agents.join(", ")
            ),
        );
        let mut loopherd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        if let Some(pid) = leash {
            loopherd.env(LEASH_ENV, pid.to_string());
        }
        let config = root.path().join("config");
        before(&state);
        let broker = match on {
            Started::Path => {
                set_env(&mut loopherd, root.path(), Some(&bin));
                Broker::start(loopherd, &config, "lead-k", "k")
            }
            Started::RecordedPath => {
                set_env(&mut loopherd, root.path(), None);
                let recorded = path_with([&bin]);
                let recorded = recorded.to_str().unwrap();
                Broker::start_with_path(loopherd, &config, "lead-k", "k", recorded)
            }
        };
        World { root, broker }
    }

    /// Runs loopherd with `args` in `pane`, or outside any pane, where only the
    /// shepherd's runs see the stub herdr.
    fn run(&self, pane: Option<&str>, args: &[&str]) -> Output {
        self.loopherd(pane, args).output().unwrap()
    }

    fn loopherd(&self, pane: Option<&str>, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        let bin = self.root.path().join("bin");
        set_env(&mut cmd, self.root.path(), pane.is_none().then_some(&bin));
        cmd.env_remove("LOOPHERD_BROKER_OF");
        match pane {
            Some(pane) => cmd.env("HERDR_PANE_ID", pane),
            None => cmd.env_remove("HERDR_PANE_ID"),
        };
        cmd.args(args);
        cmd
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.root.path().join("calls")).unwrap_or_default()
    }
}

/// Where the broker finds the stub herdr: the PATH it starts with, or only
/// the PATH its lead's launch recorded.
enum Started {
    Path,
    RecordedPath,
}

fn set_env(cmd: &mut Command, root: &Path, herdr_bin: Option<&PathBuf>) {
    cmd.env("XDG_STATE_HOME", root.join("state"))
        .env("LOOPHERD_CONFIG_DIR", root.join("config"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("PATH", path_with(herdr_bin))
        .env("HERDR_SOCKET_PATH", SOCKET)
        .env_remove("CLAUDE_PID");
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into()
}

#[test]
fn the_shepherds_read_asks_herdr_for_the_members_recent_unwrapped_lines() {
    let world = World::new();

    let read = world.run(None, &["read", "lh-9", "--lines", "5"]);

    assert_eq!(stdout(&read), "one\ntwo\n");
    assert_eq!(
        world.calls(),
        "agent list\nagent read w1:p3 --source recent-unwrapped --lines 5 --format text\n"
    );
}

#[test]
fn a_leads_read_goes_through_its_broker_for_its_own_herds_workers_alone() {
    let world = World::new();

    let read = world.run(Some("w1:p1"), &["read", "lh-1"]);
    let outside = world.run(Some("w1:p1"), &["read", "lh-9"]);

    assert_eq!(stdout(&read), "one\ntwo\n");
    assert_eq!(
        world.calls(),
        "agent list\nagent read w1:p2 --source recent-unwrapped --lines 40 --format text\n"
    );
    assert!(!outside.status.success());
    assert_eq!(
        String::from_utf8_lossy(&outside.stderr),
        "loopherd read: lead-k's broker refused read: lh-9 is in herd g; \
         lead-k reaches only herd k's workers\n"
    );
}

#[test]
fn a_leads_broker_runs_herdr_from_its_recorded_path_not_the_one_it_started_with() {
    let world = World::with_herdr_on(Started::RecordedPath, None, |_| {});

    let read = world.run(Some("w1:p1"), &["read", "lh-1"]);

    assert_eq!(stdout(&read), "one\ntwo\n");
    assert_eq!(
        world.calls(),
        "agent list\nagent read w1:p2 --source recent-unwrapped --lines 40 --format text\n"
    );
}

#[test]
fn a_leads_status_goes_through_its_broker_and_shows_its_own_herd_alone() {
    let world = World::new();

    let status = world.run(Some("w1:p1"), &["status"]);
    let strays = world.run(Some("w1:p1"), &["status", "--strays"]);

    assert_eq!(
        stdout(&status),
        "k\n  lead-k (lead)  idle  -  -  w1:t1/w1:p1\n  lh-1           idle  -  -  w1:t1/w1:p2\n"
    );
    assert_eq!(world.calls(), "agent list\n");
    assert!(!strays.status.success());
    assert!(
        String::from_utf8_lossy(&strays.stderr).contains(
            "lead-k's broker refused status: strays are herdr's agents outside every herd"
        ),
        "{strays:?}"
    );
}

#[test]
fn a_leads_status_from_under_its_settings_goes_through_its_broker_outside_any_pane() {
    let world = World::new();
    let settings = world.root.path().join("config/sandbox/lead-k.json");
    let loopherd = world.loopherd(None, &["status"]);
    let mut shell = fakes::sh();
    // The trailing exit keeps sh from exec'ing loopherd in its own place.
    shell
        .arg("-c")
        .arg("\"$LOOPHERD\" status; exit $?")
        .args(["sh", "--settings"])
        .arg(&settings)
        .env("LOOPHERD", env!("CARGO_BIN_EXE_loopherd"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF");
    for (key, value) in loopherd.get_envs() {
        if let Some(value) = value {
            shell.env(key, value);
        }
    }

    let status = shell.output().unwrap();

    assert_eq!(
        stdout(&status),
        "k\n  lead-k (lead)  idle  -  -  w1:t1/w1:p1\n  lh-1           idle  -  -  w1:t1/w1:p2\n"
    );
}

#[test]
fn read_refuses_more_lines_than_its_cap() {
    let world = World::new();

    let read = world.run(None, &["read", "lh-9", "--lines", "1001"]);

    assert_eq!(read.status.code(), Some(2));
    assert_eq!(world.calls(), "");
}

#[cfg(unix)]
#[test]
fn status_in_a_sandbox_whose_pane_holds_no_lead_is_refused_before_herdr() {
    use std::os::unix::fs::PermissionsExt;
    // Root writes past file modes, so nothing is read-only to it.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    /// Makes the state dir writable again, so it can be removed.
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let world = World::new();
    let state = world.root.path().join("state/loopherd");
    let _restore = Restore(state.clone());
    let _ = fs::set_permissions(state.join("ledger.lock"), fs::Permissions::from_mode(0o444));
    fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();

    let mut status = world.loopherd(Some("w1:p9"), &["status"]);
    let bin = world.root.path().join("bin");
    set_env(&mut status, world.root.path(), Some(&bin));
    let out = status.output().unwrap();

    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("so it can't run loopherd status itself"),
        "{out:?}"
    );
    assert_eq!(world.calls(), "");
}

/// Records the test process as the shepherd's Claude in w1:p1, lead-k's pane
/// id, and runs loopherd there as the shepherd with `args`.
fn run_as_shepherd_in_lead_ks_pane(world: &World, args: &[&str]) -> Output {
    let start = own_start();
    let pid = std::process::id();
    let record = format!(
        r#"{{"pane": "w1:p1", "socket": "{SOCKET}", "process": {{"pid": {pid}, "start": {start}}},
        "session": "s-1", "at": "2026-11-19T00:00:00Z", "used": true}}"#
    );
    fs::write(
        world.root.path().join("state/loopherd/shepherd.json"),
        record,
    )
    .unwrap();
    let mut cmd = world.loopherd(Some("w1:p1"), args);
    let bin = world.root.path().join("bin");
    set_env(&mut cmd, world.root.path(), Some(&bin));
    cmd.env("CLAUDE_PID", pid.to_string()).output().unwrap()
}

#[test]
fn the_shepherds_status_runs_directly_in_a_pane_whose_id_a_lead_once_had() {
    let world = World::new();

    let out = run_as_shepherd_in_lead_ks_pane(&world, &["status"]);

    let shown = stdout(&out);
    assert!(shown.contains("lh-9"), "{shown}");
    assert!(shown.contains("strays"), "{shown}");
}

#[test]
fn the_shepherds_read_runs_directly_in_a_pane_whose_id_a_lead_once_had() {
    let world = World::new();

    let out = run_as_shepherd_in_lead_ks_pane(&world, &["read", "lh-9", "--lines", "5"]);

    assert_eq!(stdout(&out), "one\ntwo\n");
    assert_eq!(
        world.calls(),
        "agent list\nagent read w1:p3 --source recent-unwrapped --lines 5 --format text\n"
    );
}

#[test]
fn a_second_broker_for_a_served_lead_stands_down() {
    let world = World::new();

    let second = world.run(None, &["broker", "lead-k"]);

    assert!(second.status.success(), "{second:?}");
    assert_eq!(
        String::from_utf8_lossy(&second.stderr),
        "loopherd broker: a broker already serves lead-k\n"
    );
    let read = world.run(Some("w1:p1"), &["read", "lh-1"]);
    assert_eq!(stdout(&read), "one\ntwo\n");
}

#[test]
fn a_broker_exits_once_the_process_it_is_leashed_to_is_killed() {
    let mut leash = idle_process();
    let mut world = World::leashed_to(leash.id());
    let read = world.run(Some("w1:p1"), &["read", "lh-1"]);
    assert_eq!(stdout(&read), "one\ntwo\n");

    let died = Instant::now();
    leash.kill().unwrap();
    leash.wait().unwrap();

    assert_stopped_promptly(&world.root.path().join("config"), "lead-k", died);
    // Only catches a hang: on a busy disk, removing its pid file can take a broker seconds.
    assert!(world.broker.wait_exited(Duration::from_secs(30)));
}

/// A process that runs until killed and starts nothing that could outlive it.
#[cfg(windows)]
#[test]
fn a_request_held_open_without_delete_sharing_is_answered_once_and_removed_once_let_go() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    let mut held = None;
    let world = World::with_herdr_on(Started::Path, None, |state| {
        let requests = state.join("broker/lead-k/requests");
        fs::create_dir_all(&requests).unwrap();
        let mut request = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(requests.join("0-001.json"))
            .unwrap();
        std::io::Write::write_all(
            &mut request,
            br#"{"op":{"read":{"name":"lh-1","lines":5}}}"#,
        )
        .unwrap();
        held = Some((request, requests.join("0-001.json")));
    });
    let (request, path) = held.unwrap();
    let reply = world
        .root
        .path()
        .join("config/broker/lead-k/replies/0-001.json");
    wait_for("the broker never answered", || reply.exists());

    std::thread::sleep(Duration::from_secs(1));
    let reads_while_held = world.calls().matches("agent read").count();
    assert!(
        path.exists(),
        "the hold never kept the broker from removing the request"
    );
    drop(request);
    wait_for("the broker never removed the request", || !path.exists());

    assert_eq!(reads_while_held, 1);
    assert_eq!(world.calls().matches("agent read").count(), 1);
}

/// Polls until `done` holds, failing with `what` after ten seconds.
#[cfg(windows)]
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let given_up = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < given_up, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn idle_process() -> std::process::Child {
    Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// This test binary, started suspended, so it runs nothing until killed.
#[cfg(windows)]
fn idle_process() -> std::process::Child {
    use std::os::windows::process::CommandExt;
    Command::new(std::env::current_exe().unwrap())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}
