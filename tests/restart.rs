//! `loopherd restart --self` through the binary.

mod brokers;
#[cfg(windows)]
mod ctrl_break;
mod fakes;
mod no_herdr;

use brokers::{Broker, held};
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const SOCKET: &str = "/run/herdr/herdr.sock";

fn write_member(state: &Path) {
    fs::create_dir_all(state.join("loopherd/handoffs/lh-1")).unwrap();
    fs::create_dir_all(state.join("loopherd/handoffs/shepherd")).unwrap();
    fs::write(
        state.join("loopherd/handoffs/lh-1/handoff.md"),
        "## State\n",
    )
    .unwrap();
    fs::write(
        state.join("loopherd/ledger.json"),
        format!(
            r#"{{"lh-1": {{"name": "lh-1", "pane_id": "w1:p1", "session_id": null,
                "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
                "prompt_sent": true, "created": "2026-11-01T00:00:00Z", "socket": "{SOCKET}",
                "role": "lead", "herd": "h"}}}}"#
        ),
    )
    .unwrap();
}

/// Run from lh-1's pane, with no herdr on PATH.
fn run(state: &Path, args: &[&str]) -> Output {
    command(state, args).output().unwrap()
}

fn command(state: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    command
        .args(args)
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", state.join("config"))
        .env("CLAUDE_CONFIG_DIR", state.join("claude"))
        // install-hook into this claude dir puts the skill under HOME.
        .env("HOME", state.join("home"))
        .env("PATH", "")
        .env("HERDR_PANE_ID", "w1:p1")
        .env("HERDR_SOCKET_PATH", SOCKET);
    command
}

/// Lead lh-1's broker; killed on drop.
fn start_broker(state: &Path) -> Broker {
    Broker::start(command(state, &[]), &state.join("config"), "lh-1", "h")
}

/// Whether process `pid` has `path` open.
#[cfg(unix)]
fn has_open(pid: u32, path: &Path) -> bool {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|fd| fs::read_link(fd.ok()?.path()).ok())
        .any(|target| target == path)
}

fn waiter_holds_its_claim(state: &Path) -> bool {
    held(&File::open(state.join("loopherd/restarts/lh-1.waiter.lock")).unwrap())
}

#[test]
fn self_restart_returns_at_once_and_leaves_a_detached_waiter_holding_the_claim() {
    let state = tempfile::tempdir().unwrap();
    write_member(state.path());
    let broker = start_broker(state.path());
    let out = run(state.path(), &["report", "--kind", "handoff", "at step 3"]);
    assert!(out.status.success(), "{out:?}");

    // `output` waits for stdout to close, so a waiter holding it would hang here.
    let out = run(state.path(), &["restart", "--self"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("lh-1 restarts in this pane once"),
        "{out:?}"
    );
    assert!(waiter_holds_its_claim(state.path()));
    // The broker lives on, so only the waiter may keep the claim open.
    #[cfg(unix)]
    let claim = state.path().join("loopherd/restarts/lh-1.waiter.lock");
    #[cfg(unix)]
    assert!(!has_open(broker.pid(), &claim.canonicalize().unwrap()));

    let again = run(state.path(), &["restart", "--self"]);
    assert_eq!(
        String::from_utf8_lossy(&again.stderr).trim(),
        "loopherd restart: lh-1 already has a restart waiting for its stop"
    );

    // As if another restart consumed the handoff: the waiter exits and lets
    // go, which it couldn't while the broker still held the claim.
    fs::remove_file(state.path().join("loopherd/handoffs/lh-1/handoff.md")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while waiter_holds_its_claim(state.path()) {
        assert!(Instant::now() < deadline, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(broker);
}

#[cfg(windows)]
#[test]
fn ctrl_break_on_a_waiters_hidden_console_leaves_it_waiting() {
    let state = tempfile::tempdir().unwrap();
    write_member(state.path());
    let broker = start_broker(state.path());
    let out = run(state.path(), &["report", "--kind", "handoff", "at step 3"]);
    assert!(out.status.success(), "{out:?}");
    let out = run(state.path(), &["restart", "--self"]);
    assert!(out.status.success(), "{out:?}");

    ctrl_break::break_on_the_console_of(waiter_started_by(&broker, state.path()));

    std::thread::sleep(Duration::from_secs(1));
    assert!(waiter_holds_its_claim(state.path()));
    fs::remove_file(state.path().join("loopherd/handoffs/lh-1/handoff.md")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while waiter_holds_its_claim(state.path()) {
        assert!(Instant::now() < deadline, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The pid lh-1's claim records, once the waiter's replaces the broker's.
#[cfg(windows)]
fn waiter_started_by(broker: &Broker, state: &Path) -> u32 {
    let claim = state.join("loopherd/restarts/lh-1.waiter.lock");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let record = fs::read_to_string(&claim).unwrap();
        let recorded = record.split_whitespace().next();
        match recorded.and_then(|pid| pid.parse().ok()) {
            Some(pid) if pid != broker.pid() => return pid,
            _ => assert!(Instant::now() < deadline, "no waiter in {record:?}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn restart_wait_refuses_without_the_claim_self_restart_hands_it() {
    let state = tempfile::tempdir().unwrap();
    write_member(state.path());
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["restart-wait", "lh-1"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_RESTART_WAITER_FD", "0")
        .env("PATH", "")
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("doesn't hold lh-1's self-restart claim"),
        "{out:?}"
    );
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn self_restart_hands_its_waiter_the_clears_counted_at_its_claim() {
    let state = tempfile::tempdir().unwrap();
    write_member(state.path());
    let restarts = state.path().join("loopherd/restarts");
    fs::create_dir_all(&restarts).unwrap();
    // The count is the file's length.
    fs::write(restarts.join("lh-1.clears"), "...").unwrap();
    let broker = start_broker(state.path());
    let out = run(state.path(), &["report", "--kind", "handoff", "at step 3"]);
    assert!(out.status.success(), "{out:?}");

    let out = run(state.path(), &["restart", "--self"]);

    assert!(out.status.success(), "{out:?}");
    let claim = restarts.join("lh-1.waiter.lock");
    let holders = brokers::holders_of(&claim);
    let [waiter] = holders[..] else {
        panic!("not one waiter: {holders:?}");
    };
    let handed = b"LOOPHERD_RESTART_WAITER_CLEARS=3";
    // Another process's environment is its parent's until its exec is done.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fs::read(format!("/proc/{waiter}/environ"))
        .unwrap()
        .split(|b| *b == 0)
        .any(|var| var == handed)
    {
        assert!(Instant::now() < deadline, "the waiter was handed no count");
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::remove_file(state.path().join("loopherd/handoffs/lh-1/handoff.md")).unwrap();
    while waiter_holds_its_claim(state.path()) {
        assert!(Instant::now() < deadline, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(broker);
}

#[cfg(unix)]
#[test]
fn a_waiter_stops_on_a_clear_counted_since_the_count_it_was_handed() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let state = tempfile::tempdir().unwrap();
    write_member(state.path());
    let reports = state.path().join("loopherd/reports/lh-1");
    fs::create_dir_all(&reports).unwrap();
    let mailbox = reports.join("mailbox.jsonl");
    fs::write(
        &mailbox,
        r#"{"at": "2026-11-01T09:00:00Z", "kind": "handoff", "text": "at step 3"}
{"at": "2026-11-01T09:30:00Z", "kind": "stop", "crons": 0, "background": {"shells": 0, "subagents": 0, "other": 0}}
"#,
    )
    .unwrap();
    let bin = state.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let agents = r#"{"result": {"agents": [{"name": "lh-1", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle"}]}}"#;
    fakes::executable(
        &bin.join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"agent list\") echo '{agents}' ;;\n  *) exit 1 ;;\nesac\n"
        ),
    );
    let restarts = state.path().join("loopherd/restarts");
    fs::create_dir_all(&restarts).unwrap();
    // One /clear counted after the claim, which read none, and before this waiter.
    fs::write(restarts.join("lh-1.clears"), ".").unwrap();
    let claim = File::create(restarts.join("lh-1.waiter.lock")).unwrap();
    let fd = claim.as_raw_fd();
    let mut wait = command(state.path(), &["restart-wait", "lh-1"]);
    wait.env("LOOPHERD_RESTART_WAITER_FD", fd.to_string())
        .env("LOOPHERD_RESTART_WAITER_CLEARS", "0")
        .env("PATH", &bin)
        .env_remove("HERDR_PANE_ID");
    // SAFETY: fcntl is async-signal-safe.
    unsafe {
        wait.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        })
    };

    let out = wait.output().unwrap();

    assert!(out.status.success(), "{out:?}");
    let said = fs::read_to_string(&mailbox).unwrap();
    assert!(
        said.contains("another restart of lh-1 ended without using its handoff"),
        "{said}"
    );
}

/// The shepherd's handoff record naming pane w1:p1 and this test process as
/// its Claude, a handoff written after it, the hooks in, and a config.toml
/// with no `self_restart` key, so the switch is on by default.
fn write_shepherd(state: &Path) {
    let me = std::process::id();
    let start = fakes::own_start();
    fs::create_dir_all(state.join("loopherd/handoffs/lh-1")).unwrap();
    fs::create_dir_all(state.join("loopherd/handoffs/shepherd")).unwrap();
    fs::write(
        state.join("loopherd/shepherd.json"),
        format!(
            r#"{{"pane": "w1:p1", "socket": "{SOCKET}", "process": {{"pid": {me}, "start": {start}}},
                "session": "s-1", "at": "2026-11-19T10:00:00Z", "used": false}}"#
        ),
    )
    .unwrap();
    fs::write(
        state.join("loopherd/handoffs/shepherd/handoff.md"),
        "## Next\n",
    )
    .unwrap();
    fs::create_dir_all(state.join("config")).unwrap();
    fs::write(state.join("config/config.toml"), "").unwrap();
    let settings = state.join("claude/settings.json");
    let out = run(
        state,
        &["install-hook", "--settings", settings.to_str().unwrap()],
    );
    assert!(out.status.success(), "{out:?}");
}

fn as_shepherd(state: &Path, args: &[&str], stdin: &str) -> Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(args)
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", state.join("config"))
        .env("CLAUDE_CONFIG_DIR", state.join("claude"))
        // install-hook into this claude dir puts the skill under HOME.
        .env("HOME", state.join("home"))
        .env("CLAUDE_PID", std::process::id().to_string())
        .env("PATH", "")
        .env("HERDR_PANE_ID", "w1:p1")
        .env("HERDR_SOCKET_PATH", SOCKET)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn shepherd_waiter_holds_its_claim(state: &Path) -> bool {
    held(&File::open(state.join("loopherd/restarts/shepherd.waiter.lock")).unwrap())
}

#[test]
fn the_shepherd_arms_its_own_restart_and_a_prompt_in_its_pane_cancels_it() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());

    let out = as_shepherd(state.path(), &["restart", "--self"], "");
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.starts_with("Armed: you restart yourself in pane w1:p1"),
        "{said}"
    );
    assert!(shepherd_waiter_holds_its_claim(state.path()));

    let prompt = r#"{"hook_event_name":"UserPromptSubmit","prompt":"wait"}"#;
    let out = as_shepherd(state.path(), &["prompt-hook"], prompt);
    assert!(out.status.success(), "{out:?}");
    let told: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let context = told["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains("self-restart is cancelled"), "{context}");

    let deadline = Instant::now() + Duration::from_secs(10);
    while shepherd_waiter_holds_its_claim(state.path()) {
        assert!(Instant::now() < deadline, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(100));
    }
    let saved = fs::read_to_string(state.path().join("loopherd/shepherd.json")).unwrap();
    assert!(saved.contains(r#""state": "cancelled""#), "{saved}");
}

#[test]
fn restart_self_names_the_configured_quiet_minutes() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());
    fs::write(
        state.path().join("config/config.toml"),
        "[shepherd]\nself_restart_quiet = 2\n",
    )
    .unwrap();

    let out = as_shepherd(state.path(), &["restart", "--self"], "");

    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("sends no prompt here for 2 minutes"),
        "{said}"
    );
    let prompt = r#"{"hook_event_name":"UserPromptSubmit","prompt":"stop"}"#;
    let out = as_shepherd(state.path(), &["prompt-hook"], prompt);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_shepherd_wait_without_the_claim_leaves_the_running_waiters_restart_pending() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());
    let out = as_shepherd(state.path(), &["restart", "--self"], "");
    assert!(out.status.success(), "{out:?}");

    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["restart-wait", "shepherd"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", state.path().join("config"))
        .env("LOOPHERD_RESTART_WAITER_FD", "0")
        .env("PATH", "")
        .output()
        .unwrap();

    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("doesn't hold shepherd's self-restart claim"),
        "{out:?}"
    );
    let saved = fs::read_to_string(state.path().join("loopherd/shepherd.json")).unwrap();
    assert!(saved.contains(r#""state": "pending""#), "{saved}");
    assert!(shepherd_waiter_holds_its_claim(state.path()));

    let prompt = r#"{"hook_event_name":"UserPromptSubmit","prompt":"stop"}"#;
    as_shepherd(state.path(), &["prompt-hook"], prompt);
    let deadline = Instant::now() + Duration::from_secs(10);
    while shepherd_waiter_holds_its_claim(state.path()) {
        assert!(Instant::now() < deadline, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn a_shepherd_wait_whose_handoff_record_is_gone_leaves_its_claim_to_no_notify_run() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let state = tempfile::tempdir().unwrap();
    let ran = state.path().join("notify-ran");
    fs::create_dir_all(state.path().join("config")).unwrap();
    fs::write(
        state.path().join("config/config.toml"),
        format!(
            "[notify]\nenabled = true\nherdr = false\n\
             command = ['/bin/sh', '-c', ': > \"$0\"; exec /bin/sleep 5', '{}']\n",
            ran.display()
        ),
    )
    .unwrap();
    let claim = state.path().join("loopherd/restarts/shepherd.waiter.lock");
    fs::create_dir_all(claim.parent().unwrap()).unwrap();
    let handed = File::create(&claim).unwrap();
    let fd = handed.as_raw_fd();
    let mut wait = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    wait.args(["restart-wait", "shepherd"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", state.path().join("config"))
        .env("LOOPHERD_RESTART_WAITER_FD", fd.to_string())
        .env("PATH", "");
    // Inherited as `restart --self` hands it down, but only by this child, not
    // by what other tests in this binary spawn meanwhile.
    // SAFETY: fcntl is async-signal-safe.
    unsafe {
        wait.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
    let out = wait.output().unwrap();
    drop(handed);

    assert!(
        String::from_utf8_lossy(&out.stderr).contains("the shepherd's handoff record is gone"),
        "{out:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ran.exists() {
        assert!(Instant::now() < deadline, "the notify command never ran");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(brokers::holders_of(&claim), Vec::<u32>::new());
}

#[test]
fn the_shepherds_restart_is_refused_with_the_switch_set_off() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());
    fs::write(
        state.path().join("config/config.toml"),
        "[shepherd]\nself_restart = false\n",
    )
    .unwrap();

    let out = as_shepherd(state.path(), &["restart", "--self"], "");

    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("self_restart is off"), "{said}");
}

#[test]
fn a_lead_whose_claude_pid_places_it_as_the_shepherd_is_not_armed_as_the_shepherd() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());
    write_member(state.path());
    let settings = state.path().join("config/sandbox/lh-1.json");
    // By full path: the shell runs with loopherd's empty PATH.
    #[cfg(unix)]
    let mut shell = Command::new("/bin/sh");
    #[cfg(windows)]
    let mut shell = fakes::sh();
    // The trailing exit keeps sh from exec'ing loopherd in its own place.
    shell
        .arg("-c")
        .arg("\"$LOOPHERD\" restart --self; exit $?")
        .args(["sh", "--settings"])
        .arg(&settings)
        .env("LOOPHERD", env!("CARGO_BIN_EXE_loopherd"));
    let loopherd = command(state.path(), &[]);
    for (key, value) in loopherd.get_envs() {
        if let Some(value) = value {
            shell.env(key, value);
        }
    }
    shell.env("CLAUDE_PID", std::process::id().to_string());

    let out = shell.output().unwrap();

    let said = String::from_utf8_lossy(&out.stdout);
    assert!(!said.contains("Armed: you restart yourself"), "{out:?}");
    let saved = fs::read_to_string(state.path().join("loopherd/shepherd.json")).unwrap();
    assert!(!saved.contains(r#""state": "pending""#), "{saved}");
}

fn cancel_and_wait_out_the_shepherds_waiter(state: &Path) {
    let prompt = r#"{"hook_event_name":"UserPromptSubmit","prompt":"stop"}"#;
    let out = as_shepherd(state, &["prompt-hook"], prompt);
    assert!(out.status.success(), "{out:?}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while shepherd_waiter_holds_its_claim(state) {
        assert!(Instant::now() < deadline, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_second_restart_self_while_one_is_pending_names_it_and_changes_nothing() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());
    let out = as_shepherd(state.path(), &["restart", "--self"], "");
    assert!(out.status.success(), "{out:?}");
    let record = state.path().join("loopherd/shepherd.json");
    let armed = fs::read_to_string(&record).unwrap();

    let again = as_shepherd(state.path(), &["restart", "--self"], "");

    assert!(again.status.success(), "{again:?}");
    let said = String::from_utf8_lossy(&again.stdout);
    assert!(said.starts_with("already armed at "), "{said}");
    // Not even a failed relabel of the pane: nothing was armed.
    assert_eq!(String::from_utf8_lossy(&again.stderr), "");
    assert_eq!(fs::read_to_string(&record).unwrap(), armed);
    assert!(shepherd_waiter_holds_its_claim(state.path()));
    cancel_and_wait_out_the_shepherds_waiter(state.path());
}

/// Rarely hits the race itself. Its deterministic guard is the unit test
/// `an_arm_racing_one_that_holds_the_claim_but_has_not_recorded_names_it_once_recorded`.
#[test]
fn two_concurrent_restart_selfs_arm_one_waiter_and_both_succeed() {
    let state = tempfile::tempdir().unwrap();
    write_shepherd(state.path());

    let arm = || as_shepherd(state.path(), &["restart", "--self"], "");
    let (first, second) = std::thread::scope(|s| {
        let first = s.spawn(arm);
        let second = s.spawn(arm);
        (first.join().unwrap(), second.join().unwrap())
    });

    assert!(first.status.success(), "{first:?}");
    assert!(second.status.success(), "{second:?}");
    let mut said = [&first, &second].map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    said.sort();
    assert!(said[0].starts_with("Armed: "), "{said:?}");
    assert!(said[1].starts_with("already armed at "), "{said:?}");
    cancel_and_wait_out_the_shepherds_waiter(state.path());
}
