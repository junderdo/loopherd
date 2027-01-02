//! `loopherd lead` holds its herd's start lock while it starts the lead, so
//! the shepherd's watch counts the herd led before the lead is recorded.

#[allow(dead_code)]
mod brokers;
mod fakes;
mod no_herdr;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A herdr that starts any agent idle. Each call made while `$PAUSES/<stage>`
/// is missing makes `$PAUSES/<stage>.reached` and waits for it: `ready` as
/// Claude starts, `recorded` on the first call after the ledger has the lead.
const HERDR: &str = r#"#!/bin/sh
pause() {
  : > "$PAUSES/$1.reached"
  tries=0
  while [ ! -e "$PAUSES/$1" ] && [ $tries -lt 600 ]; do sleep 0.05; tries=$((tries + 1)); done
}
if grep -q lead-h "$XDG_STATE_HOME/loopherd/ledger.json" 2>/dev/null; then pause recorded; fi
case "$1 $2" in
  "status server") echo '{"status": "running", "socket": "/run/shim/herdr.sock"}' ;;
  "agent list") echo '{"result": {"agents": []}}' ;;
  "pane list") echo '{"result": {"panes": []}}' ;;
  "tab list") echo '{"result": {"tabs": [{"tab_id": "w1:t1", "workspace_id": "w1", "label": "ws"}]}}' ;;
  "workspace list") echo '{"result": {"workspaces": [{"workspace_id": "w1", "label": "ws"}]}}' ;;
  "tab create") echo '{"result": {"tab": {"tab_id": "w1:t1"}, "root_pane": {"pane_id": "w1:p1"}}}' ;;
  "pane process-info") echo '{"result": {"process_info": {"shell_pid": 7, "foreground_process_group_id": 7, "foreground_processes": [{"pid": 7}]}}}' ;;
  "pane read") echo '$' ;;
  "agent start") pause ready
    echo '{"result": {"agent": {"name": "a", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": null}}}' ;;
  "agent get") echo '{"result": {"agent": {"name": "a", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": {"value": "s1"}}}}' ;;
  *) echo '{"result": {}}' ;;
esac
"#;

/// A machine with herd `h`, whose herdr is `herdr`.
struct Machine(tempfile::TempDir);

impl Machine {
    fn new(herdr: &str) -> Machine {
        let machine = Machine(tempfile::tempdir().unwrap());
        for dir in ["config/herds", "repo", "bin", "home", "pauses"] {
            fs::create_dir_all(machine.path(dir)).unwrap();
        }
        let repo = machine.path("repo").display().to_string();
        // prefer, so native Windows, which has no sandbox, still starts the lead
        let herd = format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n"
        );
        fs::write(machine.path("config/herds/h.toml"), herd).unwrap();
        fakes::executable(&machine.path("bin/herdr"), herdr);
        machine
    }

    fn path(&self, of: &str) -> PathBuf {
        self.0.path().join(of)
    }

    fn start_lock(&self, herd: &str) -> PathBuf {
        self.path(&format!("state/loopherd/reports/lead-start-{herd}.lock"))
    }

    fn lead(&self, herd: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        command.env_clear().envs(fakes::base_env());
        brokers::leashed(&mut command)
            .args(["lead", herd])
            .env("PATH", fakes::path_with([self.path("bin")]))
            .env("PAUSES", self.path("pauses"))
            .env("HOME", self.path("home"))
            .env("LOOPHERD_CONFIG_DIR", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"));
        command
    }

    /// Makes the herd's repo a checkout with one commit, on an origin of its own.
    fn make_repo_with_origin(&self) {
        let origin = self.path("origin.git").display().to_string();
        let git = |args: &[&str]| {
            let mut git = Command::new("git");
            let out = git.args(args).current_dir(self.path("repo")).output();
            let out = out.unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        git(&["init", "-q", "--bare", "-b", "main", &origin]);
        git(&["init", "-q", "-b", "main"]);
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(&[&id[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat());
        git(&["remote", "add", "origin", &origin]);
        git(&["push", "-q", "-u", "origin", "main"]);
    }
}

const NO_HERDR: &str = "#!/bin/sh\necho \"no herdr here\" >&2\nexit 1\n";

fn free(lock: &Path) -> bool {
    fakes::try_lock(&File::open(lock).unwrap())
}

#[test]
fn a_lead_start_while_another_holds_the_herds_start_lock_is_refused_naming_it() {
    let machine = Machine::new(NO_HERDR);
    let lock = machine.start_lock("h");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let starting = File::create(lock).unwrap();
    assert!(fakes::try_lock(&starting));

    let out = machine.lead("h").output().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("another loopherd lead h may be starting"),
        "{stderr}"
    );
    assert!(!machine.path("config/sandbox").exists());
}

#[test]
fn a_lead_start_holds_the_herds_start_lock_until_its_lead_is_recorded() {
    let machine = Machine::new(HERDR);
    machine.make_repo_with_origin();
    let mut starting = machine
        .lead("h")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut held = vec![];
    for stage in ["ready", "recorded"] {
        let reached = machine.path(&format!("pauses/{stage}.reached"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !reached.exists() && starting.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the start never got to {stage}");
            std::thread::sleep(Duration::from_millis(20));
        }
        held.push((
            stage,
            reached.exists() && !free(&machine.start_lock("h")),
            machine.path("state/loopherd/ledger.json").exists(),
        ));
        fs::write(machine.path(&format!("pauses/{stage}")), "").unwrap();
    }

    let out = starting.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(held, [("ready", true, false), ("recorded", true, true)]);
    assert!(
        free(&machine.start_lock("h")),
        "held once the start returned"
    );
}

#[test]
fn a_lead_start_for_a_herd_with_no_file_leaves_no_start_lock() {
    let machine = Machine::new(NO_HERDR);

    let out = machine.lead("crads").output().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("crads"), "{stderr}");
    assert!(!machine.start_lock("crads").exists());
}

#[test]
fn a_lead_start_lock_that_cant_be_opened_isnt_called_another_start() {
    let machine = Machine::new(NO_HERDR);
    fs::create_dir_all(machine.start_lock("h")).unwrap();

    let out = machine.lead("h").output().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("lead-start-h.lock"), "{stderr}");
    assert!(!stderr.contains("may be starting"), "{stderr}");
}
