//! `loopherd broker-restart`, the shepherd's way to put a lead's broker on
//! the current binary, refused from the lead's own pane; and brokers that
//! move onto a reinstalled loopherd by themselves.

mod brokers;
#[cfg(windows)]
mod ctrl_break;
mod fakes;
mod no_herdr;

#[cfg(target_os = "linux")]
use brokers::holders_of;
use brokers::{Broker, LEASH_ENV, assert_stopped_promptly, held, leashed, wait_recorded};
#[cfg(unix)]
use fakes::copied;
use fakes::{executable, path_with, sh_path, start_of};
use std::fs::{self, File};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
#[cfg(unix)]
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const SOCKET: &str = "/run/herdr-test.sock";

/// How long a broker told to stop may take. It only catches a hang: on a busy disk, removing
/// its pid file alone can take a broker seconds. [`assert_stopped_promptly`] is what checks
/// that a broker whose leash died doesn't linger.
const STOPS_WITHIN: Duration = Duration::from_secs(30);

/// lead-k leads herd k from pane w1:p1, with worker lh-1 in w1:p2, and a stub
/// herdr whose `agent read` prints `served`. Dropping it retires lead-k, which
/// stops any broker a restart left running, and waits until it has.
struct World {
    root: tempfile::TempDir,
    /// lead-k's Claude as the ledger records it, as JSON.
    process: String,
    /// The process standing in for lead-k's live Claude, if it has one.
    claude: Option<Child>,
    #[cfg(unix)]
    first_build: OnceLock<Arc<SharedBuild>>,
}

impl World {
    fn new() -> World {
        let claude = idle_child();
        let process = format!(
            r#"{{"pid": {}, "start": {}}}"#,
            claude.id(),
            start_of(claude.id())
        );
        let mut world = World::with_lead_process(process);
        world.claude = Some(claude);
        world
    }

    fn with_lead_process(process: String) -> World {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state/loopherd");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("ledger.json"), ledger(false, &process)).unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let agent = |name: &str, pane: &str| {
            format!(
                r#"{{"name": "{name}", "pane_id": "{pane}", "tab_id": "w1:t1", "agent_status": "idle"}}"#
            )
        };
        executable(
            &bin.join("herdr"),
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n\
                 'agent list') echo '{{\"result\": {{\"agents\": [{}, {}]}}}}' ;;\n\
                 'agent read') echo served ;;\nesac\n",
                agent("lead-k", "w1:p1"),
                agent("lh-1", "w1:p2")
            ),
        );
        World {
            root,
            process,
            claude: None,
            #[cfg(unix)]
            first_build: OnceLock::new(),
        }
    }

    fn broker(&self) -> Broker {
        Broker::start(self.loopherd(None, &[]), &self.config(), "lead-k", "k")
    }

    fn run(&self, pane: Option<&str>, args: &[&str]) -> Output {
        self.loopherd(pane, args).output().unwrap()
    }

    fn loopherd(&self, pane: Option<&str>, args: &[&str]) -> Command {
        self.loopherd_at(Path::new(env!("CARGO_BIN_EXE_loopherd")), pane, args)
    }

    fn loopherd_at(&self, program: &Path, pane: Option<&str>, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("PATH", path_with([self.root.path().join("bin")]))
            .env("HERDR_SOCKET_PATH", SOCKET)
            .env_remove("CLAUDE_PID");
        cmd.env_remove("LOOPHERD_BROKER_OF");
        leashed(&mut cmd);
        match pane {
            Some(pane) => cmd.env("HERDR_PANE_ID", pane),
            None => cmd.env_remove("HERDR_PANE_ID"),
        };
        cmd.args(args);
        cmd
    }

    fn config(&self) -> std::path::PathBuf {
        self.root.path().join("config")
    }

    fn serving(&self) -> bool {
        File::open(self.config().join("broker/lead-k.lock")).is_ok_and(|file| held(&file))
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let ledger = self.root.path().join("state/loopherd/ledger.json");
        let _ = fs::write(ledger, self::ledger(true, &self.process));
        let given_up = Instant::now() + Duration::from_secs(5);
        while self.serving() && Instant::now() < given_up {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(claude) = &mut self.claude {
            let _ = claude.kill();
            let _ = claude.wait();
        }
    }
}

fn ledger(retired: bool, process: &str) -> String {
    format!(
        r#"{{"lead-k": {{"name": "lead-k", "pane_id": "w1:p1", "session_id": null,
        "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-11-01T00:00:00Z",
        "socket": "{SOCKET}", "herd": "k", "role": "lead", "retired": {retired},
        "process": {process}}},
        "lh-1": {{"name": "lh-1", "pane_id": "w1:p2", "session_id": null,
        "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-11-01T00:00:00Z",
        "socket": "{SOCKET}", "herd": "k", "role": null}}}}"#
    )
}

/// A child that waits on its stdin, standing in for a lead's live Claude: not
/// this test, which would make every loopherd it runs that lead's own.
fn idle_child() -> Child {
    #[cfg(unix)]
    let mut idle = Command::new("/bin/sh");
    #[cfg(unix)]
    idle.args(["-c", "read line"]);
    #[cfg(windows)]
    let mut idle = Command::new("cmd");
    #[cfg(windows)]
    idle.args(["/c", "set /p line="]);
    idle.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// This test's pid with a start it never had: a lead's Claude that exited.
fn dead() -> String {
    format!(r#"{{"pid": {}, "start": 1}}"#, std::process::id())
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into()
}

/// The pid after `pid ` in `text`, ahead of `before`.
fn pid_in(text: &str, before: &str) -> u32 {
    let head = &text[..text.find(before).unwrap()];
    head.rsplit("pid ").next().unwrap().trim().parse().unwrap()
}

#[cfg(unix)]
fn exited(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(windows)]
fn exited(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: OpenProcess takes no pointers; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return true;
    }
    let mut code = 0;
    // SAFETY: `process` is open, and `code` is the call's to fill.
    let read = unsafe { GetExitCodeProcess(process, &mut code) };
    // SAFETY: opened above, and closed only here.
    unsafe { CloseHandle(process) };
    read != 0 && code != STILL_ACTIVE as u32
}

/// How many entries in `dir` are whole, not a dotted temp file still being written.
fn ready_entries(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .count()
    })
}

fn wait_with_timeout(mut child: Child, within: Duration) -> Output {
    let given_up = Instant::now() + within;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= given_up {
            let _ = child.kill();
            panic!(
                "still running after {within:?}: {:?}",
                child.wait_with_output()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[cfg(unix)] // bwrap makes the lead's sandbox
/// `bwrap` with the filesystem read-only and a pid namespace of its own, as a
/// lead's sandbox; `None` where bwrap can't make one.
fn sandboxed() -> Option<Command> {
    let bwrap = || {
        let mut bwrap = Command::new("bwrap");
        bwrap.args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-pid",
        ]);
        bwrap
    };
    bwrap()
        .arg("true")
        .status()
        .is_ok_and(|s| s.success())
        .then(bwrap)
}

#[cfg(unix)] // bwrap makes the lead's sandbox
fn inside(mut sandbox: Command, loopherd: &Command) -> Command {
    for (removed, _) in loopherd.get_envs().filter(|(_, v)| v.is_none()) {
        sandbox.arg("--unsetenv").arg(removed);
    }
    sandbox
        .arg("--")
        .arg(loopherd.get_program())
        .args(loopherd.get_args())
        .envs(loopherd.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sandbox
}

#[cfg(unix)] // bwrap makes the lead's sandbox
#[test]
fn a_command_run_inside_a_sandbox_lacks_the_variables_it_removes() {
    let Some(mut sandbox) = sandboxed() else {
        eprintln!("skipped: bwrap can't make a pid namespace here");
        return;
    };
    sandbox.env("HERDR_PANE_ID", "w9:p9").env("CLAUDE_PID", "1");
    let mut env = Command::new("env");
    env.env_remove("HERDR_PANE_ID")
        .env_remove("CLAUDE_PID")
        .env_remove("LOOPHERD_BROKER_OF");

    let seen = stdout(&inside(sandbox, &env).output().unwrap());

    let kept: Vec<_> = seen
        .lines()
        .filter(|line| line.starts_with("HERDR_PANE_ID=") || line.starts_with("CLAUDE_PID="))
        .collect();
    assert!(kept.is_empty(), "{kept:?}");
}

#[test]
fn broker_restart_replaces_a_running_broker_with_one_from_this_binary() {
    let world = World::new();
    let mut old = world.broker();
    let old_pid = old.pid();

    let restarted = stdout(&world.run(None, &["broker-restart", "lead-k"]));

    let new_pid = pid_in(&restarted, " serves");
    assert_eq!(
        restarted,
        format!(
            "asked lead-k's broker (pid {old_pid}) to stop once its request in flight is answered\n\
             restarted lead-k's broker: pid {old_pid} stopped, pid {new_pid} serves\n"
        )
    );
    assert!(old.wait_exited(Duration::from_secs(5)));
    assert_ne!(new_pid, old_pid);
    assert!(!exited(new_pid));
    assert!(world.serving());
}

#[cfg(unix)] // replaces a running exe
#[test]
fn a_reinstall_while_broker_restart_waits_still_leaves_a_broker_serving() {
    let world = World::new();
    let (started, release) = world.gate_reads();
    let installed = world.root.path().join("install/loopherd");
    let reinstall = || {
        let part = installed.with_extension("part");
        copied(env!("CARGO_BIN_EXE_loopherd"), &part);
        fs::rename(&part, &installed).unwrap();
    };
    fs::create_dir(installed.parent().unwrap()).unwrap();
    reinstall();
    let _old = world.broker();
    let in_flight = world
        .loopherd(Some("w1:p1"), &["read", "lh-1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let given_up = Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        assert!(Instant::now() < given_up, "the read never reached herdr");
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut restart = world
        .loopherd_at(&installed, None, &["broker-restart", "lead-k"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(restart.stdout.take().unwrap());
    let mut asked = String::new();
    out.read_line(&mut asked).unwrap();
    assert!(asked.starts_with("asked lead-k's broker"), "{asked}");
    reinstall();
    fs::write(&release, "").unwrap();

    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    let status = restart.wait_with_output().unwrap();
    assert!(status.status.success(), "{rest}{status:?}");
    assert!(rest.contains(" serves\n"), "{rest}");
    assert!(world.serving());
    assert_eq!(stdout(&in_flight.wait_with_output().unwrap()), "served\n");
}

#[test]
fn broker_restart_with_no_broker_running_starts_one() {
    let world = World::new();
    drop(world.broker());

    let started = stdout(&world.run(None, &["broker-restart", "lead-k"]));

    let pid = pid_in(&started, "\n");
    assert_eq!(started, format!("started lead-k's broker: pid {pid}\n"));
    assert!(world.serving());
}

/// Owes lead-k's broker a restart for `path`, as a keep of its changed `PATH` does.
fn owe(world: &World, path: &str) -> std::path::PathBuf {
    let owed = world.config().join("broker/lead-k.restart-owed");
    fs::create_dir_all(owed.parent().unwrap()).unwrap();
    fs::write(&owed, serde_json::json!(path).to_string()).unwrap();
    owed
}

fn wait_until_paid(owed: &Path) {
    let given_up = Instant::now() + Duration::from_secs(10);
    while owed.exists() {
        assert!(Instant::now() < given_up, "the restart is still owed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_broker_pays_off_a_restart_owed_for_the_path_its_launch_record_keeps() {
    let world = World::new();
    let kept = path_with([world.root.path().join("bin")]);
    let kept = kept.to_str().unwrap();
    let owed = owe(&world, kept);

    let _broker = Broker::start_with_path(
        world.loopherd(None, &[]),
        &world.config(),
        "lead-k",
        "k",
        kept,
    );

    wait_until_paid(&owed);
}

#[test]
fn broker_restart_clears_a_restart_owed_for_a_path_never_kept() {
    let world = World::new();
    let kept = path_with([world.root.path().join("bin")]);
    let _broker = Broker::start_with_path(
        world.loopherd(None, &[]),
        &world.config(),
        "lead-k",
        "k",
        kept.to_str().unwrap(),
    );
    let owed = owe(&world, "/never/kept");

    let out = world.run(None, &["broker-restart", "lead-k"]);

    assert!(out.status.success(), "{out:?}");
    wait_until_paid(&owed);
}

#[test]
fn a_broker_starts_and_can_say_why_it_failed_while_the_temp_dir_is_unusable() {
    let world = World::new();
    drop(world.broker());
    let missing = world.root.path().join("no-such-dir");
    let restart = || {
        let mut cmd = world.loopherd(None, &["broker-restart", "lead-k"]);
        for name in ["TMPDIR", "TMP", "TEMP"] {
            cmd.env(name, &missing);
        }
        cmd.output().unwrap()
    };

    let started = stdout(&restart());

    assert!(
        started.starts_with("started lead-k's broker: pid "),
        "{started}"
    );
    assert!(world.serving());

    fs::write(world.config().join("config.toml"), "[max]\nk = 0\n").unwrap();
    let err = String::from_utf8_lossy(&restart().stderr).into_owned();
    assert!(
        err.contains(": feed can't tell where to reserve names: "),
        "{err}"
    );
}

#[test]
fn broker_restart_from_a_leads_pane_is_refused_and_leaves_its_broker_alone() {
    let world = World::new();
    let mut broker = world.broker();

    let refused = world.run(Some("w1:p1"), &["broker-restart", "lead-k"]);

    assert!(!refused.status.success());
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        "loopherd broker-restart: refused: lead lead-k runs this loopherd, and broker-restart \
         is the shepherd's or the human's\n"
    );
    assert!(!broker.wait_exited(Duration::from_millis(300)));
    assert!(world.serving());
}

/// As when Claude Code relaunched the lead without its `--settings`: only the
/// ledger's claim says the Claude running this loopherd is the lead's.
#[cfg(unix)] // sh stands in for the lead's Claude
#[test]
fn broker_restart_run_by_a_lead_known_only_by_its_claimed_process_is_refused() {
    let world = World::new();
    let mut broker = world.broker();
    let sandbox = world.config().join("sandbox");
    fs::create_dir_all(&sandbox).unwrap();
    fs::write(
        sandbox.join("lead-k.lead.json"),
        r#"{"herd": "k", "args": []}"#,
    )
    .unwrap();
    let mut claude = world
        .loopherd_at(Path::new("/bin/sh"), None, &["-c"])
        // Not its last command, which sh would exec in its own place.
        .args([r#"read line; "$0" broker-restart lead-k; exit $?"#])
        .arg(env!("CARGO_BIN_EXE_loopherd"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let process = format!(
        r#"{{"pid": {}, "start": {}}}"#,
        claude.id(),
        start_of(claude.id())
    );
    let state = world.root.path().join("state/loopherd");
    fs::write(state.join("ledger.json"), ledger(false, &process)).unwrap();
    std::io::Write::write_all(&mut claude.stdin.take().unwrap(), b"go\n").unwrap();

    let refused = claude.wait_with_output().unwrap();

    assert!(!refused.status.success());
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        "loopherd broker-restart: refused: broker-restart is the shepherd's or the human's, and \
         a lead runs this loopherd\n"
    );
    assert!(!broker.wait_exited(Duration::from_millis(300)));
    assert!(world.serving());
}

#[test]
fn broker_restart_from_a_dead_leads_pane_runs_for_the_human() {
    let world = World::with_lead_process(dead());
    drop(world.broker());

    let started = stdout(&world.run(Some("w1:p1"), &["broker-restart", "lead-k"]));

    let pid = pid_in(&started, "\n");
    assert_eq!(started, format!("started lead-k's broker: pid {pid}\n"));
    assert!(world.serving());
}

#[cfg(unix)] // file modes
#[test]
fn broker_restart_that_cannot_write_the_ledger_names_the_ledger_not_a_running_lead() {
    use std::os::unix::fs::PermissionsExt;
    // Root writes past file modes, so the ledger can't be made read-only to it.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let world = World::new();
    let state = world.root.path().join("state/loopherd");
    let lock = state.join("ledger.lock");
    fs::write(&lock, "").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).unwrap();

    let refused = world.run(None, &["broker-restart", "lead-k"]);
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();

    assert!(!refused.status.success());
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        format!(
            "loopherd broker-restart: refused: this loopherd can't write the ledger (a lead's \
             sandbox, or permissions on {}), and broker-restart is the shepherd's or the human's\n",
            state.display()
        )
    );
}

#[test]
fn broker_restart_run_by_a_brokers_own_request_is_refused() {
    let world = World::new();
    let mut broker = world.broker();

    let refused = world
        .loopherd(None, &["broker-restart", "lead-k"])
        .env("LOOPHERD_BROKER_OF", "lead-k")
        .output()
        .unwrap();

    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("refused: broker-restart is the shepherd's"),
        "{refused:?}"
    );
    assert!(!broker.wait_exited(Duration::from_millis(300)));
}

/// As when a lead's gate runs `cargo test`: the broker's identity is in the
/// tests' own environment, and a helper that passed it on would refuse every restart.
#[test]
fn restarts_behave_the_same_when_the_tests_run_inside_a_broker() {
    let tests = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "broker_restart_replaces_a_running_broker_with_one_from_this_binary",
            "broker_restart_run_by_a_brokers_own_request_is_refused",
        ])
        .env("LOOPHERD_BROKER_OF", "lead-elsewhere")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let out = wait_with_timeout(tests, Duration::from_secs(60));

    let report = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{report}");
    assert!(report.contains("2 passed"), "{report}");
}

#[cfg(unix)] // bwrap makes the lead's sandbox
#[test]
fn a_sandboxed_leads_request_waits_out_a_restarts_gap_though_it_cant_see_the_restarts_pid() {
    let Some(mut sandbox) = sandboxed() else {
        eprintln!("skipped: bwrap can't make a pid namespace here");
        return;
    };
    let world = World::new();
    let brokers = world.config().join("broker");
    fs::create_dir_all(&brokers).unwrap();
    fs::create_dir_all(
        world
            .root
            .path()
            .join("state/loopherd/broker/lead-k/requests"),
    )
    .unwrap();
    // A restart in its gap: holding its lock, the old broker gone, no new one yet.
    let restart = File::create(brokers.join("lead-k.restart")).unwrap();
    // SAFETY: flock on a descriptor `restart` keeps open.
    assert_eq!(
        unsafe { libc::flock(restart.as_raw_fd(), libc::LOCK_EX) },
        0
    );
    fs::write(brokers.join("lead-k.stop"), "999999").unwrap();
    let root = world.root.path().to_str().unwrap();
    sandbox.args(["--bind", root, root]);
    let lead = world.loopherd(Some("w1:p1"), &["read", "lh-1"]);
    let mut read = inside(sandbox, &lead).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));

    assert!(
        read.try_wait().unwrap().is_none(),
        "{:?}",
        read.wait_with_output()
    );
    let _broker = world.broker();
    fs::remove_file(brokers.join("lead-k.stop")).unwrap();
    drop(restart);
    assert_eq!(stdout(&read.wait_with_output().unwrap()), "served\n");
}

#[test]
fn broker_restart_waits_for_the_old_brokers_pid_while_another_broker_takes_its_lock() {
    let world = World::new();
    let (started, release) = world.gate_reads();
    let mut old = world.broker();
    let old_pid = old.pid();
    let in_flight = world.read_in_flight(&started);
    let restart = world
        .loopherd(None, &["broker-restart", "lead-k"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stop = world.config().join("broker/lead-k.stop");
    while !stop.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }

    let second = world.run(None, &["broker-restart", "lead-k"]);
    // A broker started in the gap, as a revive's would be: it retries the lock a moment.
    let mut revived = world
        .loopherd(None, &["broker", "lead-k"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(&release, "").unwrap();
    let restarted = wait_with_timeout(restart, Duration::from_secs(20));

    assert!(!second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr)
            .contains("another loopherd broker-restart lead-k is running"),
        "{second:?}"
    );
    assert_eq!(stdout(&in_flight.wait_with_output().unwrap()), "served\n");
    assert!(old.wait_exited(STOPS_WITHIN));
    let restarted = stdout(&restarted);
    let serving = pid_in(&restarted, " serves");
    assert!(
        restarted.ends_with(&format!(
            "restarted lead-k's broker: pid {old_pid} stopped, pid {serving} serves\n"
        )),
        "{restarted}"
    );
    // Either may win the lock; the restart names whichever serves.
    assert!(!exited(serving));
    assert!(world.serving());
    assert!(!stop.exists());
    drop(world);
    let _ = revived.kill();
    let _ = revived.wait();
}

#[cfg(unix)] // bwrap makes the lead's sandbox
#[test]
fn broker_restart_from_inside_a_leads_sandbox_is_refused_with_or_without_its_pane() {
    let Some(_) = sandboxed() else {
        eprintln!("skipped: bwrap can't make a pid namespace here");
        return;
    };
    let world = World::new();
    let mut broker = world.broker();
    let requests = world
        .root
        .path()
        .join("state/loopherd/broker/lead-k/requests");
    let requests = requests.to_str().unwrap();

    for (pane, placed) in [
        (Some("w1:p1"), "this is lead lead-k's pane, and "),
        (None, ""),
    ] {
        let mut sandbox = sandboxed().unwrap();
        sandbox.args(["--bind", requests, requests]);
        let restart = world.loopherd(pane, &["broker-restart", "lead-k"]);
        let refused = inside(sandbox, &restart).output().unwrap();

        assert!(!refused.status.success(), "{pane:?}: {refused:?}");
        let err = String::from_utf8_lossy(&refused.stderr);
        assert!(
            err.starts_with(&format!(
                "loopherd broker-restart: refused: {placed}this loopherd can't write the ledger \
                 (a lead's sandbox, or permissions on "
            )) && err.ends_with("), and broker-restart is the shepherd's or the human's\n"),
            "{pane:?}: {err}"
        );
    }
    assert!(!world.config().join("broker/lead-k.stop").exists());
    assert!(!broker.wait_exited(Duration::from_millis(300)));
    assert!(world.serving());
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
/// The device and inode of the file at `path`.
fn file_id(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).unwrap();
    (meta.dev(), meta.ino())
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
/// One copy of this build, some 200 MB, that the running tests hard-link their
/// first install to, or copy where hard links are refused. It goes once no test
/// holds it.
struct SharedBuild(tempfile::TempDir);

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
impl SharedBuild {
    fn get() -> Arc<SharedBuild> {
        static CURRENT: Mutex<Weak<SharedBuild>> = Mutex::new(Weak::new());
        let mut current = CURRENT.lock().unwrap();
        current.upgrade().unwrap_or_else(|| {
            let build = Arc::new(SharedBuild(tempfile::tempdir().unwrap()));
            copied(env!("CARGO_BIN_EXE_loopherd"), build.path());
            *current = Arc::downgrade(&build);
            build
        })
    }

    fn path(&self) -> std::path::PathBuf {
        self.0.path().join("loopherd")
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
/// Hard-links `source` at `dest`, where no file is yet, or copies it there if
/// the filesystem refuses hard links, as some FUSE and network mounts do.
fn linked_or_copied(source: &Path, dest: &Path) {
    let Err(refused) = fs::hard_link(source, dest) else {
        return;
    };
    let (from, to) = (source.display(), dest.display());
    // A copy would write over the file already there.
    assert!(
        refused.kind() != std::io::ErrorKind::AlreadyExists,
        "hard-linking {from} to {to}: {refused}"
    );
    // By `cp`, as `copied` does, but keeping what it says for the panic.
    let copy = Command::new("cp").arg(source).arg(dest).output().unwrap();
    assert!(
        copy.status.success(),
        "hard-linking {from} to {to}: {refused}; then copying it: {}",
        String::from_utf8_lossy(&copy.stderr)
    );
}

#[cfg(target_os = "linux")] // /proc is a filesystem no other can hard-link from
#[test]
fn an_install_is_copied_where_its_hard_link_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (source, dest) = (Path::new("/proc/version"), dir.path().join("loopherd"));
    assert!(fs::hard_link(source, &dest).is_err());

    linked_or_copied(source, &dest);

    assert_eq!(fs::read(&dest).unwrap(), fs::read(source).unwrap());
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_that_can_be_neither_linked_nor_copied_names_its_paths_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (source, dest) = (dir.path().join("missing"), dir.path().join("loopherd"));
    let refused = fs::hard_link(&source, &dest).unwrap_err().to_string();

    let panic = std::panic::catch_unwind(|| linked_or_copied(&source, &dest)).unwrap_err();

    let said = panic.downcast_ref::<String>().unwrap();
    for part in [
        source.to_str().unwrap(),
        dest.to_str().unwrap(),
        &refused,
        "cp: ",
    ] {
        assert!(said.contains(part), "no {part:?} in {said:?}");
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
impl World {
    /// Puts this build as `loopherd` on the broker's PATH, where none is yet,
    /// and returns its path.
    fn install(&self) -> std::path::PathBuf {
        let installed = self.root.path().join("bin/loopherd");
        let build = self.first_build.get_or_init(SharedBuild::get);
        linked_or_copied(&build.path(), &installed);
        installed
    }

    /// Installs a fresh copy of this build, another file than the one it replaces.
    fn reinstall(&self) {
        self.install_from(Path::new(env!("CARGO_BIN_EXE_loopherd")));
    }

    /// Installs `source` as `loopherd` on the broker's PATH, renaming over any
    /// there, as `scripts/install` does, and returns its path.
    fn install_from(&self, source: &Path) -> std::path::PathBuf {
        let installed = self.root.path().join("bin/loopherd");
        let part = installed.with_extension("part");
        copied(source, &part);
        fs::rename(&part, &installed).unwrap();
        installed
    }

    fn broker_from(&self, program: &Path) -> Broker {
        Broker::start(
            self.loopherd_at(program, None, &[]),
            &self.config(),
            "lead-k",
            "k",
        )
    }

    /// The file the serving broker recorded it runs.
    fn recorded_file(&self) -> Option<(u64, u64)> {
        let lock = fs::read_to_string(self.config().join("broker/lead-k.lock")).ok()?;
        let (dev, ino) = lock
            .lines()
            .find_map(|l| l.strip_prefix("file "))?
            .split_once(' ')?;
        Some((dev.parse().ok()?, ino.parse().ok()?))
    }

    /// Waits until the broker records it runs `file`, failing after 10 seconds.
    fn wait_until_runs(&self, file: (u64, u64)) {
        let given_up = Instant::now() + Duration::from_secs(10);
        while self.recorded_file() != Some(file) {
            assert!(
                Instant::now() < given_up,
                "the broker still runs {:?}, not {file:?}",
                self.recorded_file()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the broker records it runs `file` or leaves the lead a note. The
    /// minute only catches a hang, as under load each startup check may take the 10s it allows.
    fn wait_until_runs_or_notes(&self, file: (u64, u64)) {
        let given_up = Instant::now() + Duration::from_secs(60);
        while self.recorded_file() != Some(file) && notes(self).is_empty() {
            assert!(
                Instant::now() < given_up,
                "the broker still runs {:?}, not {file:?}, and left no note",
                self.recorded_file()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn serving_pid(&self) -> u32 {
        fs::read_to_string(self.config().join("broker/lead-k.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn read_as_lead(&self) -> String {
        stdout(&self.run(Some("w1:p1"), &["read", "lh-1"]))
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_broker_moves_onto_a_reinstalled_loopherd_after_its_next_request_keeping_its_pid() {
    let world = World::new();
    let installed = world.install();
    let broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));

    world.reinstall();
    let reinstalled = file_id(&installed);
    assert_eq!(world.read_as_lead(), "served\n");

    world.wait_until_runs(reinstalled);
    assert_eq!(world.serving_pid(), broker.pid());
    assert!(world.serving());
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_broker_keeps_its_lock_held_through_the_exec_onto_a_reinstall() {
    if Command::new("flock").arg("--version").output().is_err() {
        eprintln!("skipped: no flock(1) on PATH to probe the broker's lock with");
        return;
    }
    let world = World::new();
    let installed = world.install();
    let _broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let seen = world.root.path().join("seen");
    let wrapper = world.root.path().join("wrapper");
    executable(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = broker ] && [ $# -eq 2 ]; then\n\
             flock -n {lock} true; case $? in 0) echo free ;; 1) echo held ;; *) echo \"flock failed $?\" ;; esac >> {seen}\n\
             fi\n\
             exec {dev_build} \"$@\"\n",
            lock = world.config().join("broker/lead-k.lock").display(),
            seen = seen.display(),
            dev_build = dev_build.display(),
        ),
    );

    world.install_from(&wrapper);
    assert_eq!(world.read_as_lead(), "served\n");

    world.wait_until_runs(file_id(dev_build));
    assert_eq!(fs::read_to_string(&seen).unwrap(), "held\n");
    assert_eq!(world.read_as_lead(), "served\n");
}

impl World {
    /// Makes herdr's `agent read` wait for a `release` file, or a minute, returning
    /// `(started, release)`: the file it touches on entry, and the one it waits for.
    fn gate_reads(&self) -> (std::path::PathBuf, std::path::PathBuf) {
        let (started, release) = (
            self.root.path().join("started"),
            self.root.path().join("release"),
        );
        let herdr = self.root.path().join("bin/herdr");
        let stub = fs::read_to_string(&herdr).unwrap();
        // Bounded, and ended by the tempdir going, so a killed test's broker isn't held serving it.
        let gated = format!(
            "touch {}; n=0; until [ -e {} ] || [ ! -d {} ] || [ $n -ge 1200 ]; \
             do sleep 0.05; n=$((n+1)); done; echo served",
            sh_path(&started),
            sh_path(&release),
            sh_path(self.root.path())
        );
        executable(&herdr, stub.replace("echo served", &gated));
        (started, release)
    }

    /// Starts the lead's `read lh-1` and waits until it reaches herdr.
    fn read_in_flight(&self, started: &Path) -> std::process::Child {
        let read = self.start_read();
        let given_up = Instant::now() + Duration::from_secs(10);
        while !started.exists() {
            assert!(Instant::now() < given_up, "the read never reached herdr");
            std::thread::sleep(Duration::from_millis(20));
        }
        read
    }

    /// Starts the lead's `read lh-1`, keeping its output.
    fn start_read(&self) -> std::process::Child {
        self.loopherd(Some("w1:p1"), &["read", "lh-1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Waits until `count` requests sit in the broker's queue, then until the broker has
    /// handed each to a lane: a status asked after another was answered is listed in a
    /// later round than the first, which began after those requests were written.
    fn wait_handed_to_lanes(&self, count: usize) {
        let requests = self
            .root
            .path()
            .join("state/loopherd/broker/lead-k/requests");
        let given_up = Instant::now() + Duration::from_secs(10);
        while ready_entries(&requests) < count {
            assert!(
                Instant::now() < given_up,
                "the requests never reached the broker"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        for _ in 0..2 {
            let status = self.run(Some("w1:p1"), &["status"]);
            assert!(status.status.success(), "{status:?}");
        }
    }

    /// Waits until the broker, its leash dead, refuses new requests, by asking for status
    /// until it is refused.
    fn wait_refusing(&self) {
        let given_up = Instant::now() + Duration::from_secs(10);
        loop {
            let status = self.run(Some("w1:p1"), &["status"]);
            if String::from_utf8_lossy(&status.stderr).contains("takes no new requests") {
                return;
            }
            assert!(
                Instant::now() < given_up,
                "the broker never refused: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_reinstall_mid_request_answers_that_request_then_moves_the_broker() {
    let world = World::new();
    let (started, release) = world.gate_reads();
    let installed = world.install();
    let broker = world.broker_from(&installed);
    let in_flight = world.read_in_flight(&started);

    world.reinstall();
    let reinstalled = file_id(&installed);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(&release, "").unwrap();

    assert_eq!(stdout(&in_flight.wait_with_output().unwrap()), "served\n");
    world.wait_until_runs(reinstalled);
    assert_eq!(world.serving_pid(), broker.pid());
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn two_quick_reinstalls_end_with_the_newest_serving() {
    let world = World::new();
    let (started, release) = world.gate_reads();
    let installed = world.install();
    let _broker = world.broker_from(&installed);
    let in_flight = world.read_in_flight(&started);

    world.reinstall();
    world.reinstall();
    let newest = file_id(&installed);
    fs::write(&release, "").unwrap();

    assert_eq!(stdout(&in_flight.wait_with_output().unwrap()), "served\n");
    world.wait_until_runs(newest);
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
fn notes(world: &World) -> Vec<String> {
    let mailbox = world
        .root
        .path()
        .join("state/loopherd/reports/lead-k/mailbox.jsonl");
    fs::read_to_string(mailbox)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn the_startup_check_fails_naming_a_config_toml_the_broker_cant_read() {
    let world = World::new();
    let config = world.config();
    fs::create_dir_all(config.join("sandbox")).unwrap();
    fs::write(
        config.join("sandbox/lead-k.lead.json"),
        r#"{"herd": "k", "args": []}"#,
    )
    .unwrap();
    fs::create_dir_all(config.join("herds")).unwrap();
    fs::write(config.join("herds/k.toml"), "repo = \"/\"\n").unwrap();
    let out = world.run(None, &["broker", "lead-k", "--check"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    fs::write(config.join("config.toml"), "[max]\nk = 0\n").unwrap();

    let out = world.run(None, &["broker", "lead-k", "--check"]);

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("feed can't tell where to reserve names") && err.contains("config.toml"),
        "{err}"
    );
}

#[test]
fn a_broker_that_fails_at_start_says_why_to_whoever_started_it() {
    let world = World::new();
    let config = world.config();
    fs::create_dir_all(config.join("sandbox")).unwrap();
    fs::write(
        config.join("sandbox/lead-k.lead.json"),
        r#"{"herd": "k", "args": []}"#,
    )
    .unwrap();
    fs::create_dir_all(config.join("herds")).unwrap();
    fs::write(config.join("herds/k.toml"), "repo = \"/\"\n").unwrap();
    fs::write(config.join("config.toml"), "[max]\nk = 0\n").unwrap();

    let out = world.run(None, &["broker-restart", "lead-k"]);

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("it exited at once")
            && err.contains(": feed can't tell where to reserve names: ")
            && err.contains("config.toml"),
        "{err}"
    );
}

/// Waits until `done` returns None, failing with what it last returned after 10s.
fn wait_until_none(mut done: impl FnMut() -> Option<String>) {
    let given_up = Instant::now() + Duration::from_secs(10);
    while let Some(left) = done() {
        assert!(Instant::now() < given_up, "{left}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What process `pid`'s stderr is open on.
#[cfg(target_os = "linux")] // /proc
fn stderr_of(pid: u32) -> std::path::PathBuf {
    fs::read_link(format!("/proc/{pid}/fd/2")).unwrap()
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn a_started_broker_lets_go_of_its_start_errors_file_once_it_serves() {
    let world = World::new();
    drop(world.broker());
    let started = stdout(&world.run(None, &["broker-restart", "lead-k"]));
    let pid = pid_in(&started, "\n");
    let dir = world.config().canonicalize().unwrap().join("broker");

    wait_until_none(|| {
        let unnamed: Vec<_> = fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .filter_map(|fd| fs::read_link(fd.ok()?.path()).ok())
            .filter(|file| file.starts_with(&dir) && file.to_string_lossy().ends_with(" (deleted)"))
            .collect();
        (!unnamed.is_empty()).then(|| format!("the broker still has {unnamed:?} open"))
    });

    assert_eq!(stderr_of(pid), Path::new("/dev/null"));
    assert!(world.serving());
}

/// An open one shows there only on Windows, where it is deleted as its last handle closes.
#[test]
fn a_serving_broker_leaves_no_start_errors_file_in_its_dir() {
    let world = World::new();
    drop(world.broker());
    stdout(&world.run(None, &["broker-restart", "lead-k"]));

    wait_until_none(|| {
        let left: Vec<_> = fs::read_dir(world.config().join("broker"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(".tmp"))
            .collect();
        (!left.is_empty()).then(|| format!("{left:?} left in the broker's dir"))
    });

    assert!(world.serving());
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn a_broker_run_by_hand_keeps_its_stderr_once_it_serves() {
    let world = World::new();
    drop(world.broker());
    // Left by the killed broker, it would pass for the next one's.
    let _ = fs::remove_file(world.config().join("broker/lead-k.pid"));
    let log = world.root.path().canonicalize().unwrap().join("said");
    let mut broker = world
        .loopherd(None, &["broker", "lead-k"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    wait_recorded(&world.config(), "lead-k");
    // Answered only once it takes requests, past where a started one lets go of its stderr.
    let read = world.run(Some("w1:p1"), &["read", "lh-1"]);
    let stderr = stderr_of(broker.id());
    broker.kill().unwrap();
    broker.wait().unwrap();

    assert_eq!(stdout(&read), "served\n");
    assert_eq!(stderr, log);
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_that_exits_at_once_is_noted_once_and_the_old_broker_serves_until_the_next_install() {
    let world = World::new();
    let installed = world.install();
    let broker = world.broker_from(&installed);
    let running = file_id(&installed);
    let probes = world.root.path().join("probes");
    let broken = world.root.path().join("broken");
    executable(
        &broken,
        format!("#!/bin/sh\necho \"$@\" >> {}\nexit 1\n", probes.display()),
    );
    world.install_from(&broken);

    assert_eq!(world.read_as_lead(), "served\n");
    wait_for_a_note(&world);
    assert_eq!(world.read_as_lead(), "served\n");
    std::thread::sleep(Duration::from_millis(300));

    let notes = notes(&world);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("failed its startup check (exit status: 1)")
            && notes[0].contains("the shepherd runs loopherd broker-restart lead-k"),
        "{}",
        notes[0]
    );
    assert_eq!(
        fs::read_to_string(&probes).unwrap(),
        "broker lead-k --check\n"
    );
    assert_eq!(world.recorded_file(), Some(running));
    assert_eq!(world.serving_pid(), broker.pid());

    world.reinstall();
    let fixed = file_id(&installed);
    assert_eq!(world.read_as_lead(), "served\n");
    world.wait_until_runs(fixed);
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_broker_started_from_another_loopherd_than_paths_stays_on_it() {
    let world = World::new();
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    world.install();
    let _broker = world.broker_from(dev_build);
    world.wait_until_runs(file_id(dev_build));

    assert_eq!(world.read_as_lead(), "served\n");
    std::thread::sleep(Duration::from_millis(1500));

    assert_eq!(world.recorded_file(), Some(file_id(dev_build)));
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
/// Waits until the lead's mailbox holds a note, failing after 10 seconds.
fn wait_for_a_note(world: &World) {
    let given_up = Instant::now() + Duration::from_secs(10);
    while notes(world).is_empty() {
        assert!(
            Instant::now() < given_up,
            "no note reached the lead's mailbox"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_landing_while_the_new_image_starts_still_ends_with_the_newest_serving() {
    let world = World::new();
    let installed = world.install();
    let mut broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let served = world.root.path().join("served");
    let newest = world.serving_recorder(&served);
    let starting = world.root.path().join("starting");
    // Moves the newest install in, as a copy would need room for another whole build, and
    // exits if it can't, as a broker with no newer install to follow rightly stays put.
    executable(
        &starting,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = broker ] && [ $# -eq 2 ]; then\n\
             mv {newest} {installed} || exit 1\n\
             fi\n\
             exec {dev_build} \"$@\"\n",
            newest = newest.display(),
            installed = installed.display(),
            dev_build = dev_build.display(),
        ),
    );

    world.install_from(&starting);
    assert_eq!(world.read_as_lead(), "served\n");

    // Ends on the broker's move, its note or its exit; the minute only catches a hang,
    // as under load each of its two startup checks may take the 10s it allows.
    let given_up = Instant::now() + Duration::from_secs(60);
    while !served.exists() && notes(&world).is_empty() {
        assert!(
            !broker.wait_exited(Duration::ZERO),
            "the broker exited while its new image started"
        );
        assert!(Instant::now() < given_up, "the newest install never served");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(notes(&world), Vec::<String>::new());
    assert_eq!(world.read_as_lead(), "served\n");
    assert_eq!(fs::read_to_string(&served).unwrap(), "replacement\n");
    assert_eq!(world.recorded_file(), Some(file_id(dev_build)));
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
impl World {
    /// A loopherd that adds a line to `served` for each broker it serves as, then
    /// runs this build: a second file to install without a second copy.
    fn serving_recorder(&self, served: &Path) -> std::path::PathBuf {
        let replacement = self.root.path().join("replacement");
        executable(
            &replacement,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = broker ] && [ $# -eq 2 ]; then echo replacement >> {served}; fi\n\
                 exec {dev_build} \"$@\"\n",
                served = served.display(),
                dev_build = env!("CARGO_BIN_EXE_loopherd"),
            ),
        );
        replacement
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_replaced_during_its_check_is_followed_without_a_note() {
    let world = World::new();
    let installed = world.install();
    let _broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let served = world.root.path().join("served");
    let replacement = world.serving_recorder(&served);
    let replacing = world.root.path().join("replacing");
    executable(
        &replacing,
        format!(
            "#!/bin/sh\n\
             mv {replacement} {installed}\n\
             exec {dev_build} \"$@\"\n",
            dev_build = dev_build.display(),
            replacement = replacement.display(),
            installed = installed.display(),
        ),
    );

    world.install_from(&replacing);
    world.wait_until_runs_or_notes(file_id(dev_build));

    assert_eq!(notes(&world), Vec::<String>::new());
    assert_eq!(world.recorded_file(), Some(file_id(dev_build)));
    assert_eq!(fs::read_to_string(&served).unwrap(), "replacement\n");
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_replaced_while_its_check_fails_is_followed_without_a_note() {
    let world = World::new();
    let installed = world.install();
    let _broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let served = world.root.path().join("served");
    let replacement = world.serving_recorder(&served);
    let failing = world.root.path().join("failing");
    executable(
        &failing,
        format!(
            "#!/bin/sh\n\
             mv {replacement} {installed}\n\
             exit 1\n",
            replacement = replacement.display(),
            installed = installed.display(),
        ),
    );

    world.install_from(&failing);
    world.wait_until_runs_or_notes(file_id(dev_build));

    assert_eq!(notes(&world), Vec::<String>::new());
    assert_eq!(world.recorded_file(), Some(file_id(dev_build)));
    assert_eq!(fs::read_to_string(&served).unwrap(), "replacement\n");
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_that_vanishes_during_its_check_is_noted() {
    let world = World::new();
    let installed = world.install();
    let _broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let vanishing = world.root.path().join("vanishing");
    executable(
        &vanishing,
        format!(
            "#!/bin/sh\n\
             rm {installed}\n\
             exec {dev_build} \"$@\"\n",
            dev_build = dev_build.display(),
            installed = installed.display(),
        ),
    );

    world.install_from(&vanishing);
    wait_for_a_note(&world);

    let notes = notes(&world);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains(&format!(
            "{}, which vanished during its startup check",
            installed.display()
        )),
        "{}",
        notes[0]
    );
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_that_vanishes_during_its_check_and_comes_back_is_followed() {
    let world = World::new();
    let installed = world.install();
    let _broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let dev_build = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let aside = world.root.path().join("aside");
    let back = world.root.path().join("back");
    let vanishing = world.root.path().join("vanishing");
    executable(
        &vanishing,
        format!(
            "#!/bin/sh\n\
             [ -e {back} ] || mv {installed} {aside}\n\
             exec {dev_build} \"$@\"\n",
            back = back.display(),
            installed = installed.display(),
            aside = aside.display(),
            dev_build = dev_build.display(),
        ),
    );

    world.install_from(&vanishing);
    wait_for_a_note(&world);
    fs::write(&back, "").unwrap();
    fs::rename(&aside, &installed).unwrap();
    // Recorded as the binary the script execs, which only following the script reaches.
    world.wait_until_runs(file_id(dev_build));

    assert_eq!(notes(&world).len(), 1, "{:?}", notes(&world));
    let lock = fs::read_to_string(world.config().join("broker/lead-k.lock")).unwrap();
    assert!(!lock.lines().any(|l| l.starts_with("failed ")), "{lock}");
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn an_install_that_cant_serve_the_leads_config_is_noted_and_the_old_broker_serves_on() {
    let world = World::new();
    let installed = world.install();
    let broker = world.broker_from(&installed);
    let running = file_id(&installed);
    fs::write(world.config().join("herds/k.toml"), "repo = = \"/\"\n").unwrap();

    world.reinstall();
    assert_eq!(world.read_as_lead(), "served\n");
    wait_for_a_note(&world);
    std::thread::sleep(Duration::from_millis(300));

    let notes = notes(&world);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("failed its startup check") && notes[0].contains("herd k"),
        "{}",
        notes[0]
    );
    let (dev, ino) = file_id(&installed);
    let lock = fs::read_to_string(world.config().join("broker/lead-k.lock")).unwrap();
    assert!(lock.contains(&format!("\nfailed {dev} {ino}\n")), "{lock}");
    assert_eq!(world.recorded_file(), Some(running));
    assert_eq!(world.serving_pid(), broker.pid());
    assert_eq!(world.read_as_lead(), "served\n");
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_non_executable_install_is_noted_once_and_the_old_broker_serves_on() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let installed = world.install();
    let broker = world.broker_from(&installed);
    let running = file_id(&installed);
    let unrunnable = world.root.path().join("unrunnable");
    fs::write(&unrunnable, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&unrunnable, fs::Permissions::from_mode(0o644)).unwrap();

    world.install_from(&unrunnable);
    assert_eq!(world.read_as_lead(), "served\n");
    wait_for_a_note(&world);
    assert_eq!(world.read_as_lead(), "served\n");
    std::thread::sleep(Duration::from_millis(1500));

    let notes = notes(&world);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("Permission denied"), "{}", notes[0]);
    assert_eq!(world.recorded_file(), Some(running));
    assert_eq!(world.serving_pid(), broker.pid());
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_non_executable_loopherd_earlier_on_path_doesnt_stop_the_broker_following() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let stray = world.root.path().join("stray");
    fs::create_dir(&stray).unwrap();
    fs::write(stray.join("loopherd"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(stray.join("loopherd"), fs::Permissions::from_mode(0o644)).unwrap();
    let installed = world.install();
    let mut loopherd = world.loopherd_at(&installed, None, &[]);
    loopherd.env(
        "PATH",
        format!(
            "{}:{}:/usr/bin:/bin",
            stray.display(),
            world.root.path().join("bin").display()
        ),
    );
    let _broker = Broker::start(loopherd, &world.config(), "lead-k", "k");
    world.wait_until_runs(file_id(&installed));

    world.reinstall();
    let reinstalled = file_id(&installed);
    assert_eq!(world.read_as_lead(), "served\n");

    world.wait_until_runs(reinstalled);
    assert!(notes(&world).is_empty(), "{:?}", notes(&world));
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
/// What credentials a guarded lead's broker sets, as `credentials::lead_env` and `broker::lead_env` do.
const CREDENTIALS_VARIABLES: [&str; 5] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "SSH_AUTH_SOCK",
    "GIT_CONFIG_COUNT",
    "GIT_SSH_COMMAND",
];

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
impl World {
    /// Makes herd k guard merges by credentials, with its key, token and
    /// ssh Host block in place and a repo whose origin is on github.com.
    fn guard_by_credentials(&self) {
        let repo = self.root.path().join("repo");
        fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "git@github.com:o/r.git"],
        ] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let config = self.config();
        fs::create_dir_all(config.join("herds")).unwrap();
        fs::write(
            config.join("herds/k.toml"),
            format!(
                "repo = \"{}\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n",
                repo.display()
            ),
        )
        .unwrap();
        let key = config.join("credentials/k.key");
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::write(&key, "key").unwrap();
        fs::write(config.join("credentials/k.token"), "the-token\n").unwrap();
        fs::create_dir_all(config.join("ssh")).unwrap();
        fs::write(
            config.join("ssh/config"),
            format!(
                "Host loopherd-k\n  HostName github.com\n  User git\n  IdentityFile \"{}\"\n  \
                 IdentitiesOnly yes\n  IdentityAgent none\n",
                key.display()
            ),
        )
        .unwrap();
    }

    /// A loopherd that appends the environment of each broker it serves as to `seen`, then runs this build.
    fn env_recording_install(&self, seen: &Path) -> std::path::PathBuf {
        let wrapper = self.root.path().join("recording");
        executable(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = broker ] && [ $# -eq 2 ]; then env >> {seen}; fi\n\
                 exec {dev_build} \"$@\"\n",
                seen = seen.display(),
                dev_build = env!("CARGO_BIN_EXE_loopherd"),
            ),
        );
        wrapper
    }
}

#[cfg(unix)] // a broker follows a reinstall by exec, only on Unix
#[test]
fn a_move_after_the_herd_left_the_credentials_guard_leaves_no_credentials_in_the_new_broker() {
    let world = World::new();
    world.guard_by_credentials();
    let installed = world.install();
    let mut loopherd = world.loopherd_at(&installed, None, &[]);
    for name in CREDENTIALS_VARIABLES {
        loopherd.env_remove(name);
    }
    let _broker = Broker::start(loopherd, &world.config(), "lead-k", "k");
    world.wait_until_runs(file_id(&installed));

    fs::write(world.config().join("herds/k.toml"), "repo = \"/\"\n").unwrap();
    let seen = world.root.path().join("seen");
    world.install_from(&world.env_recording_install(&seen));
    assert_eq!(world.read_as_lead(), "served\n");
    world.wait_until_runs(file_id(Path::new(env!("CARGO_BIN_EXE_loopherd"))));

    let seen = fs::read_to_string(&seen).unwrap();
    for name in CREDENTIALS_VARIABLES.iter().chain(&["GIT_CONFIG_KEY_0"]) {
        assert!(
            !seen.lines().any(|l| l.starts_with(&format!("{name}="))),
            "{name} survived the move:\n{seen}"
        );
    }
}

#[cfg(unix)] // /proc
/// The state letter and parent of process `pid`, while it is in /proc.
fn state_and_parent(pid: u32) -> Option<(String, u32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?.to_string();
    let parent = fields.next()?.parse().ok()?;
    Some((state, parent))
}

#[cfg(target_os = "linux")] // /proc
/// Children of `pid` left as zombies.
fn zombies_of(pid: u32) -> Vec<u32> {
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|child| {
            state_and_parent(*child).is_some_and(|(state, parent)| state == "Z" && parent == pid)
        })
        .collect()
}

#[cfg(target_os = "linux")] // /proc
/// The one process that keeps `claim` open. A child the waiter forks to run herdr has it open
/// too until it execs, so this looks again until one is left.
fn sole_holder_of(claim: &Path) -> u32 {
    let given_up = Instant::now() + Duration::from_secs(10);
    loop {
        let holders = holders_of(claim);
        if let [holder] = holders[..] {
            return holder;
        }
        assert!(
            Instant::now() < given_up,
            "expected one waiter holding the claim, found {holders:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn a_restart_waiter_spawned_before_a_move_is_reaped_once_it_exits() {
    let world = World::new();
    let handoff = world
        .root
        .path()
        .join("state/loopherd/handoffs/lead-k/handoff.md");
    fs::create_dir_all(handoff.parent().unwrap()).unwrap();
    fs::write(&handoff, "## State\n").unwrap();
    let installed = world.install();
    let broker = world.broker_from(&installed);
    world.wait_until_runs(file_id(&installed));
    let claim = world
        .root
        .path()
        .join("state/loopherd/restarts/lead-k.waiter.lock");
    let reported = world.run(Some("w1:p1"), &["report", "--kind", "handoff", "at step 3"]);
    assert!(reported.status.success(), "{reported:?}");
    let restart = world.run(Some("w1:p1"), &["restart", "--self"]);
    assert!(restart.status.success(), "{restart:?}");
    assert!(held(&File::open(&claim).unwrap()));
    let waiter = sole_holder_of(&claim);

    world.reinstall();
    let reinstalled = file_id(&installed);
    assert_eq!(world.read_as_lead(), "served\n");
    world.wait_until_runs(reinstalled);
    fs::remove_file(&handoff).unwrap();
    // The claim is released before the waiter finishes exiting, so wait on the process itself.
    let given_up = Instant::now() + Duration::from_secs(10);
    while state_and_parent(waiter).is_some_and(|(state, _)| state != "Z") {
        assert!(Instant::now() < given_up, "the waiter never exited");
        std::thread::sleep(Duration::from_millis(50));
    }

    let given_up = Instant::now() + Duration::from_secs(2);
    while !zombies_of(broker.pid()).is_empty() {
        assert!(
            Instant::now() < given_up,
            "the broker left {:?} unreaped",
            zombies_of(broker.pid())
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A process standing in for a test that starts a broker; SIGKILLed on drop.
struct Leash(Child);

impl Leash {
    #[cfg(unix)]
    fn new() -> Leash {
        Leash(Command::new("sleep").arg("600").spawn().unwrap())
    }

    /// This test binary, suspended, so it runs nothing until killed.
    #[cfg(windows)]
    fn new() -> Leash {
        use std::os::windows::process::CommandExt;
        let idle = Command::new(std::env::current_exe().unwrap())
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Leash(idle)
    }

    fn pid(&self) -> String {
        self.0.id().to_string()
    }

    /// Returns the moment just before it died.
    fn kill(&mut self) -> Instant {
        let dying = Instant::now();
        let _ = self.0.kill();
        let _ = self.0.wait();
        dying
    }

    /// SIGKILLs the leash and leaves it unreaped, as a stopped parent would, returning the
    /// moment just before it died.
    #[cfg(unix)]
    fn kill_leaving_a_zombie(&mut self) -> Instant {
        let pid = libc::pid_t::try_from(self.0.id()).unwrap();
        let dying = Instant::now();
        // SAFETY: SIGKILL to a child this test spawned and has not reaped.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        let given_up = Instant::now() + Duration::from_secs(2);
        while state_and_parent(self.0.id()).is_none_or(|(state, _)| state != "Z") {
            assert!(Instant::now() < given_up, "the leash never became a zombie");
            std::thread::sleep(Duration::from_millis(10));
        }
        dying
    }
}

impl Drop for Leash {
    fn drop(&mut self) {
        self.kill();
    }
}

impl World {
    #[cfg(unix)] // PR_SET_PDEATHSIG
    /// lead-k's broker with an unusable `leash`, or none, and [`World::noted_gh`]. It is
    /// killed with this test's thread instead.
    fn unleashed_broker(&self, leash: Option<&str>) -> Broker {
        self.noted_gh();
        let mut loopherd = self.loopherd(None, &[]);
        match leash {
            Some(value) => loopherd.env(LEASH_ENV, value),
            None => loopherd.env_remove(LEASH_ENV),
        };
        // SAFETY: prctl is async-signal-safe.
        unsafe {
            loopherd.pre_exec(
                || match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) {
                    -1 => Err(std::io::Error::last_os_error()),
                    _ => Ok(()),
                },
            );
        }
        Broker::start(loopherd, &self.config(), "lead-k", "k")
    }

    #[cfg(unix)] // unleashed_broker
    /// Puts a stand-in gh first on the brokers' PATH, and gives the file each run of it notes
    /// its arguments in.
    fn noted_gh(&self) -> std::path::PathBuf {
        let noted = self.root.path().join("gh-runs");
        executable(
            &self.root.path().join("bin/gh"),
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", sh_path(&noted)),
        );
        noted
    }

    fn broker_leashed_to(&self, leash: &Leash) -> Broker {
        let mut loopherd = self.loopherd(None, &[]);
        loopherd.env(LEASH_ENV, leash.pid());
        let broker = Broker::start(loopherd, &self.config(), "lead-k", "k");
        wait_recorded(&self.config(), "lead-k");
        broker
    }

    fn stops_serving_within(&self, within: Duration) -> bool {
        let given_up = Instant::now() + within;
        while self.serving() {
            if Instant::now() >= given_up {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

#[test]
fn a_broker_exits_and_frees_its_lock_once_the_process_it_is_leashed_to_is_killed() {
    let world = World::new();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);
    assert_eq!(
        stdout(&world.run(Some("w1:p1"), &["read", "lh-1"])),
        "served\n"
    );

    let died = leash.kill();

    assert_stopped_promptly(&world.config(), "lead-k", died);
    assert!(broker.wait_exited(STOPS_WITHIN));
    assert!(!world.serving());
}

#[cfg(unix)] // a zombie
#[test]
fn a_broker_exits_once_the_process_it_is_leashed_to_dies_unreaped() {
    let world = World::new();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);

    let died = leash.kill_leaving_a_zombie();

    assert_stopped_promptly(&world.config(), "lead-k", died);
    assert!(broker.wait_exited(STOPS_WITHIN));
    assert!(!world.serving());
}

#[test]
fn a_request_in_flight_when_the_leash_dies_is_answered_before_the_broker_exits() {
    let world = World::new();
    let (started, release) = world.gate_reads();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);
    let in_flight = world.read_in_flight(&started);

    let died = leash.kill();
    world.wait_refusing();
    assert!(
        !broker.wait_exited(Duration::ZERO),
        "exited with a request in flight"
    );
    fs::write(&release, "").unwrap();

    let read = wait_with_timeout(in_flight, Duration::from_secs(10));
    assert_eq!(stdout(&read), "served\n");
    assert_stopped_promptly(&world.config(), "lead-k", died);
    assert!(broker.wait_exited(STOPS_WITHIN));
}

#[test]
fn a_request_that_hangs_after_the_leash_dies_holds_the_broker_only_for_the_leash_grace() {
    let world = World::new();
    let (started, _never_released) = world.gate_reads();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);
    let in_flight = world.read_in_flight(&started);

    leash.kill();

    assert!(broker.wait_exited(Duration::from_secs(10)));
    assert!(!world.serving());
    let read = wait_with_timeout(in_flight, Duration::from_secs(10));
    assert!(!read.status.success());
}

#[test]
fn a_request_abandoned_at_the_leash_grace_is_answered_as_failed_and_not_left_to_run_again() {
    let world = World::new();
    let (started, _never_released) = world.gate_reads();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);
    let in_flight = world.read_in_flight(&started);

    leash.kill();

    let exit = broker
        .exit_within(Duration::from_secs(10))
        .expect("the broker kept serving");
    assert!(!exit.success(), "{exit:?}");
    let read = wait_with_timeout(in_flight, Duration::from_secs(10));
    assert!(!read.status.success());
    let stderr = String::from_utf8_lossy(&read.stderr);
    assert!(stderr.contains("it may have partly run"), "{stderr}");
    let requests = world
        .root
        .path()
        .join("state/loopherd/broker/lead-k/requests");
    assert_eq!(fs::read_dir(requests).unwrap().count(), 0);
}

#[test]
fn a_request_queued_behind_one_in_flight_when_the_leash_dies_is_refused_unstarted() {
    let world = World::new();
    let (started, release) = world.gate_reads();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);
    let in_flight = world.read_in_flight(&started);
    let queued = world.start_read();
    world.wait_handed_to_lanes(2);

    let died = leash.kill();
    world.wait_refusing();
    fs::remove_file(&started).unwrap();
    fs::write(&release, "").unwrap();

    let read = wait_with_timeout(in_flight, Duration::from_secs(10));
    assert_eq!(stdout(&read), "served\n");
    let refused = wait_with_timeout(queued, Duration::from_secs(10));
    assert_stopped_promptly(&world.config(), "lead-k", died);
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("takes no new requests"),
        "{refused:?}"
    );
    assert!(broker.wait_exited(STOPS_WITHIN));
    assert!(!started.exists(), "the queued read reached herdr");
}

#[test]
fn a_request_queued_behind_one_that_hangs_past_the_leash_grace_is_refused_unstarted() {
    let world = World::new();
    let (started, _never_released) = world.gate_reads();
    let mut leash = Leash::new();
    let mut broker = world.broker_leashed_to(&leash);
    let in_flight = world.read_in_flight(&started);
    let queued = world.start_read();
    world.wait_handed_to_lanes(2);

    leash.kill();

    assert!(broker.wait_exited(Duration::from_secs(10)));
    let abandoned = wait_with_timeout(in_flight, Duration::from_secs(10));
    let abandoned = String::from_utf8_lossy(&abandoned.stderr);
    assert!(abandoned.contains("it may have partly run"), "{abandoned}");
    let refused = wait_with_timeout(queued, Duration::from_secs(10));
    let refused = String::from_utf8_lossy(&refused.stderr);
    assert!(refused.contains("so it never ran"), "{refused}");
    assert!(!refused.contains("partly run"), "{refused}");
}

#[test]
fn a_broker_broker_restart_starts_carries_the_leash_it_was_run_with() {
    let world = World::new();
    drop(world.broker());
    let mut leash = Leash::new();

    let started = world
        .loopherd(None, &["broker-restart", "lead-k"])
        .env(LEASH_ENV, leash.pid())
        .output()
        .unwrap();
    let pid = pid_in(&stdout(&started), "\n");
    assert!(world.serving());
    wait_recorded(&world.config(), "lead-k");

    let died = leash.kill();

    assert_stopped_promptly(&world.config(), "lead-k", died);
    assert!(world.stops_serving_within(STOPS_WITHIN));
    let given_up = Instant::now() + STOPS_WITHIN;
    while !exited(pid) {
        assert!(Instant::now() < given_up, "broker pid {pid} still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)] // PR_SET_PDEATHSIG
#[test]
fn a_broker_with_no_usable_leash_serves_as_it_did_before() {
    let world = World::new();
    for leash in [None, Some(""), Some("not-a-pid"), Some("0")] {
        let mut broker = world.unleashed_broker(leash);

        assert!(!broker.wait_exited(Duration::from_millis(500)), "{leash:?}");
        assert_eq!(
            stdout(&world.run(Some("w1:p1"), &["read", "lh-1"])),
            "served\n",
            "{leash:?}"
        );
    }
}

#[cfg(unix)] // World::unleashed_broker
#[test]
fn only_an_unleashed_broker_has_gh_renew_its_leads_token() {
    let world = World::new();
    let noted = world.noted_gh();
    let unleashed = world.unleashed_broker(None);
    let given_up = Instant::now() + STOPS_WITHIN;
    while !fs::read_to_string(&noted).is_ok_and(|runs| runs.contains("auth token")) {
        assert!(Instant::now() < given_up, "the broker never ran gh");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(unleashed);
    fs::remove_file(&noted).unwrap();
    // Three answers take it rounds past the first, which would have started gh.
    let served_without_gh = || {
        for _ in 0..3 {
            let read = world.run(Some("w1:p1"), &["read", "lh-1"]);
            assert_eq!(stdout(&read), "served\n");
        }
        assert!(!noted.exists(), "a test's broker ran gh");
    };

    let leashed = world.broker();
    served_without_gh();
    drop(leashed);
    stdout(&world.run(None, &["broker-restart", "lead-k"]));
    served_without_gh();
}

/// Ctrl+Break on a broker's console, as one of its console children could raise it.
#[cfg(windows)]
mod on_ctrl_break {
    use super::ctrl_break::break_on_the_console_of;
    use super::*;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    #[test]
    fn a_broker_on_a_hidden_console_of_its_own_serves_on() {
        let world = World::new();
        drop(world.broker());
        let started = stdout(&world.run(None, &["broker-restart", "lead-k"]));

        break_on_the_console_of(pid_in(&started, "\n"));

        std::thread::sleep(Duration::from_secs(1));
        assert!(world.serving());
    }

    #[test]
    fn a_broker_sharing_its_starters_console_stops() {
        let world = World::new();
        let mut shell = world.loopherd_at(Path::new("cmd.exe"), None, &["/d", "/c"]);
        shell
            .arg(env!("CARGO_BIN_EXE_loopherd"))
            .creation_flags(CREATE_NO_WINDOW);
        let broker = Broker::start(shell, &world.config(), "lead-k", "k");

        break_on_the_console_of(broker.pid());

        let given_up = Instant::now() + Duration::from_secs(10);
        while world.serving() {
            assert!(Instant::now() < given_up, "the broker serves on");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
