//! `loopherd start` and the bare `loopherd` that points to it, through the binary.

mod fakes;
mod no_herdr;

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

#[test]
fn start_stops_at_an_invalid_herd_file_with_the_line_herds_prints() {
    let machine = Machine::new();
    let work = machine.dir.path().join("work");
    let init = Command::new("git").arg("init").arg(&work).output().unwrap();
    assert!(init.status.success(), "{init:?}");
    let herds = machine.dir.path().join("config/herds");
    fs::create_dir_all(&herds).unwrap();
    let repo = work.display().to_string();

    for (rest, finding) in [
        ("colour = 1\n", "unknown field `colour`"),
        (
            "[template.t]\nparams = []\nprompt = \"go\"\n[queue]\nsource = \"\"\ntemplate = \"t\"\nmax = 1\n",
            "source",
        ),
    ] {
        fs::write(herds.join("h.toml"), format!("repo = {repo:?}\n{rest}")).unwrap();

        let out = machine.loopherd(&["start"]);

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(stdout.contains("  herd h: invalid h.toml: "), "{stdout}");
        assert!(stdout.contains(finding), "{stdout}");
        assert!(stdout.contains("h.toml by hand"), "{stdout}");
        assert_eq!(stdout.matches("    fix: ").count(), 1, "{stdout}");
    }
}

#[cfg(unix)]
#[test]
fn start_probes_the_sandbox_from_each_repo_not_from_home() {
    let machine = Machine::new();
    executable(
        &machine.bin.join("claude"),
        "#!/bin/sh\ncase \"$*\" in\n'auth status') echo '{\"loggedIn\": true}' ;;\n\
         *) if [ -f .tool-versions ]; then echo '2.1.319 (Claude Code)'; \
         else echo '2.0.0 (Claude Code)'; fi ;;\nesac\n",
    );
    let herds = machine.dir.path().join("config/herds");
    fs::create_dir_all(&herds).unwrap();
    let herd_on = |herd: &str| {
        let repo = machine.dir.path().join(herd);
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            herds.join(format!("{herd}.toml")),
            format!("repo = {repo:?}\n[lead]\nprompt = \"go\"\n"),
        )
        .unwrap();
        repo
    };
    let pinned = herd_on("pinned");
    let old = herd_on("old");
    fs::write(pinned.join(".tool-versions"), "claude 2.1.319\n").unwrap();

    let out = machine.loopherd(&["start"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let too_old: Vec<&str> = (stdout.lines().filter(|l| l.contains("is older"))).collect();
    assert_eq!(too_old.len(), 1, "{stdout}");
    let failure = format!("  sandbox {}: can't start: ", old.display());
    assert!(too_old[0].starts_with(&failure), "{stdout}");
}
