use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Names the process whose exit stops a broker, so one a killed test started doesn't outlive it.
pub const LEASH_ENV: &str = "LOOPHERD_BROKER_LEASH_PID";

/// Leashes the brokers `loopherd` starts, itself or through `broker-restart`, to this test process.
/// It also keeps them from running gh on the login of whoever runs the tests (D512).
pub fn leashed(loopherd: &mut Command) -> &mut Command {
    loopherd.env(LEASH_ENV, std::process::id().to_string())
}

/// A lead's broker, with the launch record `loopherd lead` keeps; killed on drop.
pub struct Broker(Child);

impl Broker {
    /// Runs `loopherd`, which carries the test's environment, as lead
    /// `lead`'s broker for herd `herd`, and waits until it serves. Leashed
    /// to this test unless `loopherd` already sets or removes the leash.
    #[allow(dead_code)] // Not every test file that starts a broker leaves its PATH unrecorded.
    pub fn start(loopherd: Command, config: &Path, lead: &str, herd: &str) -> Broker {
        let record = serde_json::json!({"herd": herd, "args": []});
        Broker::start_recorded(loopherd, config, lead, herd, record)
    }

    /// As [`Broker::start`], with `path` kept as the PATH the lead's launch recorded.
    #[allow(dead_code)] // Not every test file that starts a broker records a PATH.
    pub fn start_with_path(
        loopherd: Command,
        config: &Path,
        lead: &str,
        herd: &str,
        path: &str,
    ) -> Broker {
        let record = serde_json::json!({"herd": herd, "args": [], "path": path});
        Broker::start_recorded(loopherd, config, lead, herd, record)
    }

    fn start_recorded(
        mut loopherd: Command,
        config: &Path,
        lead: &str,
        herd: &str,
        record: serde_json::Value,
    ) -> Broker {
        if !loopherd.get_envs().any(|(name, _)| name == LEASH_ENV) {
            leashed(&mut loopherd);
        }
        assert!(
            is_leashed(&loopherd) || has_own_gh(&loopherd),
            "an unleashed broker runs gh on the real login: put a stand-in gh in its PATH's first dir"
        );
        let sandbox = config.join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(
            sandbox.join(format!("{lead}.lead.json")),
            record.to_string(),
        )
        .unwrap();
        // A broker reads its herd file at start, for whether it guards merges by credentials.
        let herd_file = config.join(format!("herds/{herd}.toml"));
        if !herd_file.exists() {
            fs::create_dir_all(herd_file.parent().unwrap()).unwrap();
            fs::write(&herd_file, "repo = \"/\"\n").unwrap();
        }
        let child = loopherd
            .args(["broker", lead])
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let lock = config.join(format!("broker/{lead}.lock"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !File::open(&lock).is_ok_and(|file| held(&file)) {
            assert!(Instant::now() < deadline, "the broker never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        Broker(child)
    }
}

impl Broker {
    #[allow(dead_code)] // Not every test file that starts a broker reads its pid.
    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Whether it exits within `within`.
    #[allow(dead_code)] // Not every test file that starts a broker waits on it.
    pub fn wait_exited(&mut self, within: Duration) -> bool {
        self.exit_within(within).is_some()
    }

    /// How it exits, if it does within `within`.
    #[allow(dead_code)] // Not every test file that starts a broker waits on it.
    pub fn exit_within(&mut self, within: Duration) -> Option<ExitStatus> {
        let given_up = Instant::now() + within;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= given_up {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether `loopherd` sets a leash its broker takes.
fn is_leashed(loopherd: &Command) -> bool {
    let leash =
        (loopherd.get_envs()).find_map(|(name, value)| (name == LEASH_ENV).then_some(value));
    let pid = leash
        .flatten()
        .and_then(|leash| leash.to_str()?.parse::<i32>().ok());
    pid.is_some_and(|pid| pid > 0)
}

/// Whether the first gh on the `PATH` that `loopherd` sets is in its first dir, a test's own.
fn has_own_gh(loopherd: &Command) -> bool {
    let path = (loopherd.get_envs()).find_map(|(name, value)| (name == "PATH").then_some(value));
    let first = path
        .flatten()
        .and_then(|path| std::env::split_paths(path).next());
    first.is_some_and(|dir| dir.join("gh").is_file())
}

/// How soon after its leash's death a broker with every request answered must have stopped:
/// under the 5s grace (`LEASH_GRACE` in src/broker.rs) it gives only a request in flight.
const PROMPTLY: Duration = Duration::from_millis(4500);

/// Waits until lead `lead`'s broker has recorded its pid, which it does just after taking its
/// lock, so that [`assert_stopped_promptly`] can't take a broker still starting for a stopped one.
#[allow(dead_code)] // Not every test file that starts a broker kills its leash.
pub fn wait_recorded(config: &Path, lead: &str) {
    let given_up = Instant::now() + Duration::from_secs(10);
    while !pid_file(config, lead).exists() {
        assert!(Instant::now() < given_up, "the broker never recorded a pid");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Fails unless `lead`'s broker, whose leash died at `died`, stops without waiting out the
/// leash grace. Goes by its pid file, not its exit: the file is gone from view as soon as the
/// broker starts removing it, but a busy disk can hold that removal, and so the exit, up for seconds.
#[allow(dead_code)] // Not every test file that starts a broker kills its leash.
pub fn assert_stopped_promptly(config: &Path, lead: &str, died: Instant) {
    while pid_file(config, lead).exists() {
        assert!(
            died.elapsed() < PROMPTLY,
            "the broker still serves {:?} after its leash died, with no request left to answer",
            died.elapsed()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pid_file(config: &Path, lead: &str) -> PathBuf {
    config.join(format!("broker/{lead}.pid"))
}

/// Processes other than this test with `path` open.
#[cfg(target_os = "linux")] // /proc
#[allow(dead_code)] // Not every test file that starts a broker looks for a claim's holders.
pub fn holders_of(path: &Path) -> Vec<u32> {
    let path = path.canonicalize().unwrap();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != std::process::id())
        .filter(|pid| {
            fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                fds.filter_map(Result::ok)
                    .any(|fd| fs::read_link(fd.path()).is_ok_and(|target| target == path))
            })
        })
        .collect()
}

/// Whether another process holds `file`'s lock. Probed shared, as a waiting client probes its
/// broker's lock, so neither probe is taken for a holder.
pub fn held(file: &File) -> bool {
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}
