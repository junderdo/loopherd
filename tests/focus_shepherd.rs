//! `loopherd focus-shepherd` through the binary, with a `herdr` on PATH that
//! records every call and runs three shepherds, each in its own pane.

mod fakes;
mod no_herdr;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const MEMBER_PANE: &str = "w1:p1";
const DEFAULT_PANE: &str = "w9:p1";
const CAELUM_PANE: &str = "w9:p2";
const LYRA_PANE: &str = "w9:p3";

/// Herd `stars` names shepherd `caelum`, herd `songs` names `lyra`, and herd
/// `plain` names none.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Fixture {
            root: tempfile::tempdir().unwrap(),
        };
        for dir in ["bin", "config/herds", "state/loopherd", "elsewhere"] {
            fs::create_dir_all(fixture.path(dir)).unwrap();
        }
        fixture.herd("stars", "shepherd = \"caelum\"\n");
        fixture.herd("songs", "shepherd = \"lyra\"\n");
        fixture.herd("plain", "");
        fixture.stub_herdr();
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn herd(&self, name: &str, shepherd: &str) {
        let repo = self.path(name);
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            self.path(&format!("config/herds/{name}.toml")),
            format!("repo = '{}'\n{shepherd}", repo.display()),
        )
        .unwrap();
    }

    fn stub_herdr(&self) {
        let agent = |name: &str, pane: &str| {
            serde_json::json!({
                "name": name, "pane_id": pane, "tab_id": "w9:t1", "agent_status": "idle"
            })
        };
        let agents = serde_json::json!({"result": {"agents": [
            agent("shepherd", DEFAULT_PANE),
            agent("shepherd-caelum", CAELUM_PANE),
            agent("shepherd-lyra", LYRA_PANE),
        ]}});
        let panes = serde_json::json!({"result": {"panes": [
            {"pane_id": MEMBER_PANE, "focused": true},
        ]}});
        fakes::executable(
            &self.path("bin/herdr"),
            format!(
                "#!/bin/sh\necho \"$@\" >> '{calls}'\ncase \"$1 $2\" in\n\
                 \"agent list\") echo '{agents}' ;;\n\
                 \"pane list\") echo '{panes}' ;;\n\
                 \"agent focus\") echo '{{\"result\":{{}}}}' ;;\n\
                 *) exit 1 ;;\nesac\n",
                calls = fakes::sh_path(&self.path("calls")),
            ),
        );
    }

    /// Records a member in [`MEMBER_PANE`], with `fields` over the defaults.
    fn member(&self, fields: serde_json::Value) {
        let mut record = serde_json::json!({
            "name": "grill-1", "pane_id": MEMBER_PANE, "session_id": "s1",
            "repo": "/nonexistent/repo", "worktree": null, "workspace": "w1",
            "prompt": null, "prompt_sent": true, "created": "2026-11-01T00:00:00Z"
        });
        for (key, value) in fields.as_object().unwrap() {
            record[key] = value.clone();
        }
        fs::write(
            self.path("state/loopherd/ledger.json"),
            serde_json::json!({ "grill-1": record }).to_string(),
        )
        .unwrap();
    }

    fn command(&self, cwd: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        command
            .arg("focus-shepherd")
            .current_dir(self.path(cwd))
            .env("LOOPHERD_CONFIG_DIR", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("PATH", fakes::path_with([self.path("bin")]))
            .env_remove("HERDR_PANE_ID")
            .env_remove("HERDR_SOCKET_PATH");
        command
    }

    fn focused(&self) -> Vec<String> {
        fs::read_to_string(self.path("calls"))
            .unwrap_or_default()
            .lines()
            .filter_map(|call| call.strip_prefix("agent focus ").map(String::from))
            .collect()
    }

    fn assert_focuses(&self, out: &Output, pane: &str) {
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("focused the shepherd's pane {pane}\n"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(self.focused(), [pane]);
    }
}

fn run(command: &mut Command) -> Output {
    command.output().unwrap()
}

#[test]
fn a_herd_members_shepherd_is_its_herds_over_its_spawners_and_the_directorys() {
    let fixture = Fixture::new();
    fixture.member(serde_json::json!({"herd": "stars", "shepherd": "shepherd-lyra"}));

    let out = run(fixture.command("songs").args(["--if-on", MEMBER_PANE]));

    fixture.assert_focuses(&out, CAELUM_PANE);
}

#[test]
fn a_member_of_a_herd_naming_no_shepherd_gets_the_default_one() {
    let fixture = Fixture::new();
    fixture.member(serde_json::json!({"herd": "plain", "shepherd": "shepherd-lyra"}));

    let out = run(fixture.command("songs").args(["--if-on", MEMBER_PANE]));

    fixture.assert_focuses(&out, DEFAULT_PANE);
}

#[test]
fn an_unherded_members_shepherd_is_the_named_one_that_spawned_it() {
    let fixture = Fixture::new();
    fixture.member(serde_json::json!({"shepherd": "shepherd-lyra"}));

    let out = run(fixture.command("stars").args(["--if-on", MEMBER_PANE]));

    fixture.assert_focuses(&out, LYRA_PANE);
}

#[test]
fn with_neither_a_herd_nor_a_spawner_the_shepherd_is_the_working_directorys() {
    for (cwd, pane) in [("stars", CAELUM_PANE), ("elsewhere", DEFAULT_PANE)] {
        let unherded = Fixture::new();
        unherded.member(serde_json::json!({}));
        let out = run(unherded.command(cwd).args(["--if-on", MEMBER_PANE]));
        unherded.assert_focuses(&out, pane);

        let unrecorded = Fixture::new();
        let out = run(unrecorded.command(cwd).args(["--if-on", MEMBER_PANE]));
        unrecorded.assert_focuses(&out, pane);
    }
}

#[test]
fn a_retired_member_that_held_the_pane_has_no_say() {
    let fixture = Fixture::new();
    fixture.member(serde_json::json!({"herd": "stars", "retired": true}));

    let out = run(fixture.command("songs").args(["--if-on", MEMBER_PANE]));

    fixture.assert_focuses(&out, LYRA_PANE);
}

#[test]
fn without_if_on_it_checks_the_callers_own_pane() {
    let fixture = Fixture::new();
    fixture.member(serde_json::json!({"herd": "stars"}));

    let out = run(fixture
        .command("elsewhere")
        .env("HERDR_PANE_ID", MEMBER_PANE));

    fixture.assert_focuses(&out, CAELUM_PANE);
}

#[test]
fn without_if_on_or_a_herdr_pane_it_refuses_and_asks_herdr_nothing() {
    for pane in [None, Some("")] {
        let fixture = Fixture::new();
        fixture.member(serde_json::json!({"herd": "stars"}));

        let out = run(fixture
            .command("elsewhere")
            .envs(pane.map(|p| ("HERDR_PANE_ID", p))));

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "refused: no pane to check; pass --if-on <pane>, or run it in a herdr pane"
            ),
            "{stderr}"
        );
        assert_ne!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
        assert!(!fixture.path("calls").exists(), "{pane:?}");
    }
}
