//! A started broker records the build it runs, and doctor reads that record
//! to tell a broker on the PATH install from one on another, on every
//! platform: Windows's file id is its volume serial and file index.

mod brokers;
mod fakes;

use brokers::Broker;
use fakes::{copied, path_with};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LOOPHERD: &str = env!("CARGO_BIN_EXE_loopherd");

/// A state dir whose ledger holds lead-k of herd k, and a config dir beside it.
struct World {
    root: tempfile::TempDir,
    /// The folder PATH finds loopherd in: the tested one's, unless a test installs another.
    on_path: PathBuf,
}

impl World {
    fn new() -> World {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state/loopherd");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("ledger.json"),
            r#"{"lead-k": {"name": "lead-k", "pane_id": "w1:p1", "session_id": null,
                "repo": "/", "worktree": null, "workspace": "w1", "prompt": null,
                "prompt_sent": true, "created": "2026-12-19T00:00:00Z",
                "herd": "k", "role": "lead"}}"#,
        )
        .unwrap();
        let on_path = Path::new(LOOPHERD).parent().unwrap().to_path_buf();
        World { root, on_path }
    }

    /// `exe` with this world's dirs, and its install first on PATH.
    fn command(&self, exe: &Path) -> Command {
        let mut command = Command::new(exe);
        command
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("LOOPHERD_CONFIG_DIR", self.root.path().join("config"))
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("PATH", path_with([&self.on_path]))
            .env("LOOPHERD_DOCTOR_OFFLINE", "1")
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF");
        command
    }

    fn start_broker(&self, exe: &Path) -> Broker {
        let config = self.root.path().join("config");
        Broker::start(self.command(exe), &config, "lead-k", "k")
    }

    /// Doctor's check of lead-k's broker, if it reports one.
    fn broker_check(&self) -> Option<serde_json::Value> {
        self.broker_check_of(self.command(Path::new(LOOPHERD)))
    }

    /// As [`World::broker_check`], from doctor run by `doctor`.
    fn broker_check_of(&self, mut doctor: Command) -> Option<serde_json::Value> {
        let out = doctor.args(["doctor", "--json"]).output().unwrap();
        let data: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
        data["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "broker lead-k")
            .cloned()
    }

    /// A copy of the tested loopherd, another install than the one on PATH.
    fn other_install(&self) -> PathBuf {
        let dir = self.root.path().join("other");
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(format!("loopherd{}", std::env::consts::EXE_SUFFIX));
        copied(LOOPHERD, &exe);
        exe
    }
}

#[test]
fn a_broker_started_from_the_path_install_is_current_to_doctor() {
    let world = World::new();
    let _broker = world.start_broker(Path::new(LOOPHERD));

    let check = world.broker_check();

    assert_eq!(check, None);
}

#[test]
fn a_broker_on_another_install_warns_naming_its_version_and_path() {
    let world = World::new();
    let other = world.other_install();
    let _broker = world.start_broker(&other);

    let check = world
        .broker_check()
        .expect("doctor checked lead-k's broker");

    let detail = check["detail"].as_str().unwrap();
    assert_eq!(check["status"], "warning", "{check}");
    let names = format!(
        "loopherd {} at {}, not the loopherd on PATH",
        env!("LOOPHERD_VERSION"),
        other.display()
    );
    assert!(detail.contains(&names), "{detail}");
    assert!(
        !detail.contains("before brokers recorded their build"),
        "{detail}"
    );
}

/// install.ps1 moves its `bin` junction onto each new release; a Windows
/// broker has no re-exec, so it stays on its release, and doctor run as its
/// own request still warns rather than awaiting a move.
#[cfg(windows)]
#[test]
fn a_broker_whose_bin_junction_moved_to_a_new_release_warns_even_inside_it() {
    let mut world = World::new();
    let release = |tag: &str| {
        let dir = world.root.path().join("releases").join(tag);
        fs::create_dir_all(&dir).unwrap();
        copied(LOOPHERD, dir.join("loopherd.exe"));
        dir
    };
    let (first, second) = (release("v1"), release("v2"));
    let bin = world.root.path().join("bin");
    junction::create(&first, &bin).unwrap();
    world.on_path = bin.clone();
    let _broker = world.start_broker(&bin.join("loopherd.exe"));
    junction::delete(&bin).unwrap();
    fs::remove_dir(&bin).unwrap();
    junction::create(&second, &bin).unwrap();

    let mut inside = world.command(Path::new(LOOPHERD));
    inside.env("LOOPHERD_BROKER_OF", "lead-k");
    let check = world
        .broker_check_of(inside)
        .expect("doctor checked lead-k's broker");

    assert_eq!(check["status"], "warning", "{check}");
    assert_eq!(
        check["fix"],
        "the shepherd runs loopherd broker-restart lead-k"
    );
}
