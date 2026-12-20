//! `loopherd start` and the bare `loopherd` that points to it, through the binary.

mod fakes;

use fakes::executable;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const LOOPHERD: &str = env!("CARGO_BIN_EXE_loopherd");

/// A machine where doctor passes: loopherd on PATH with its hooks installed
/// under a temp HOME, Claude logged in, and a herdr answering with
/// loopherd's plugin, all stubs.
struct Machine {
    dir: tempfile::TempDir,
    bin: PathBuf,
}

impl Machine {
    fn new() -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(LOOPHERD, bin.join("loopherd")).unwrap();
        #[cfg(windows)]
        fs::copy(LOOPHERD, bin.join("loopherd.exe")).unwrap();
        for program in ["bwrap", "socat"] {
            executable(&bin.join(program), "#!/bin/sh\n");
        }
        executable(
            &bin.join("claude"),
            "#!/bin/sh\ncase \"$*\" in\n'auth status') echo '{\"loggedIn\": true}' ;;\n\
             *) echo '2.1.319 (Claude Code)' ;;\nesac\n",
        );
        let plugins = serde_json::json!({
            "id": "cli:plugin",
            "result": {"type": "plugin_list", "plugins": [{
                "plugin_id": "loopherd", "name": "loopherd", "enabled": true,
                "version": env!("CARGO_PKG_VERSION"),
                "plugin_root": "/src/loopherd/herdr-plugin", "source": {"kind": "github"},
            }]},
        });
        fs::write(dir.path().join("plugins.json"), plugins.to_string()).unwrap();
        executable(
            &bin.join("herdr"),
            format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 'status server --json') echo '{{\"running\":true,\"version\":\"9.9.9\",\"socket\":\"/run/stub/herdr.sock\"}}' ;;\n\
                 'plugin list --plugin loopherd --json') cat '{}' ;;\n\
                 *) exit 64 ;;\nesac\n",
                fakes::sh_path(&dir.path().join("plugins.json"))
            ),
        );
        fs::create_dir_all(dir.path().join("claude")).unwrap();
        fs::write(dir.path().join("claude/.claude.json"), "{}").unwrap();
        fs::create_dir_all(dir.path().join("home")).unwrap();
        fs::create_dir_all(dir.path().join("work")).unwrap();
        let machine = Machine { dir, bin };
        let installed = machine.loopherd(&["install-hook"]);
        assert!(installed.status.success(), "{installed:?}");
        machine
    }

    fn loopherd(&self, args: &[&str]) -> Output {
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let root = self.dir.path();
        Command::new(
            self.bin
                .join(format!("loopherd{}", std::env::consts::EXE_SUFFIX)),
        )
        .args(args)
        .current_dir(root.join("work"))
        .env("PATH", fakes::path_with([&self.bin]))
        .env(home, root.join("home"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("LOOPHERD_CONFIG_DIR", root.join("config"))
        .env("LOOPHERD_DOCTOR_OFFLINE", "1")
        .env("GIT_CEILING_DIRECTORIES", root)
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_WORKSPACE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        .output()
        .unwrap()
    }
}

#[test]
fn bare_loopherd_is_a_usage_error_naming_loopherd_start() {
    let out = Command::new(LOOPHERD).output().unwrap();

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("new here? run `loopherd start`"),
        "{stderr}"
    );
}

#[test]
fn start_outside_a_repo_says_to_run_it_in_one() {
    let machine = Machine::new();

    let out = machine.loopherd(&["start"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run `loopherd start` inside your repo's checkout"),
        "stdout: {}\nstderr: {stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
}
