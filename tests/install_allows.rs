//! `loopherd install-allows` and the installer's offer of it (D274), always
//! against a temp `--settings` file and a temp `XDG_STATE_HOME`.

#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const LOOPHERD: &str = env!("CARGO_BIN_EXE_loopherd");
const EXTRAS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install-extras");
const FEED: &str = "Bash(loopherd feed *)";

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Sandbox {
        Sandbox {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn settings(&self) -> PathBuf {
        self.dir.path().join("claude/settings.json")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn record(&self) -> PathBuf {
        self.state().join("loopherd/allows")
    }

    /// The rules recorded for the one settings file the record holds.
    fn recorded(&self) -> Option<Vec<String>> {
        let text = fs::read_to_string(self.record()).ok()?;
        let entries: serde_json::Map<String, Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        serde_json::from_value(entries.into_iter().next()?.1).ok()
    }

    fn set_recorded(&self, rules: &[String]) {
        let text = fs::read_to_string(self.record()).unwrap();
        let mut entries: serde_json::Map<String, Value> = serde_json::from_str(&text).unwrap();
        for rules_of_one in entries.values_mut() {
            *rules_of_one = json!(rules);
        }
        fs::write(self.record(), Value::Object(entries).to_string()).unwrap();
    }

    fn write_settings(&self, value: Value) {
        fs::create_dir_all(self.settings().parent().unwrap()).unwrap();
        fs::write(self.settings(), value.to_string()).unwrap();
    }

    fn allow(&self) -> Vec<String> {
        let Ok(text) = fs::read_to_string(self.settings()) else {
            return vec![];
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        serde_json::from_value(value["permissions"]["allow"].clone()).unwrap_or_default()
    }

    fn env(&self, cmd: &mut Command) {
        cmd.env("HOME", self.dir.path().join("home"))
            .env("XDG_STATE_HOME", self.state())
            .env_remove("CLAUDE_CONFIG_DIR");
    }

    fn loopherd(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(LOOPHERD);
        cmd.arg("install-allows")
            .args(args)
            .arg("--settings")
            .arg(self.settings());
        self.env(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        out
    }

    /// Runs only the allows offer, with stdin not a terminal.
    fn offer(&self, allows: &str) -> Output {
        let mut cmd = Command::new(EXTRAS);
        cmd.args(["offers", "no", "no", "no", "no", allows, LOOPHERD])
            .arg(self.settings())
            .stdin(Stdio::null());
        self.env(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        out
    }

    /// Runs only the allows offer on a pty, typing `answer`; None where
    /// util-linux `script` isn't available.
    fn offer_on_terminal(&self, answer: &str) -> Option<String> {
        let util_linux = Command::new("script")
            .arg("--version")
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("util-linux"));
        if !util_linux {
            eprintln!("skipped: needs util-linux script");
            return None;
        }
        let shell = format!(
            "exec '{EXTRAS}' offers no no no no ask '{LOOPHERD}' '{}'",
            self.settings().display()
        );
        let mut cmd = Command::new("script");
        cmd.args(["-qec", &shell, "/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.env(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        Some(String::from_utf8_lossy(&out.stdout).replace('\r', ""))
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn all_rules() -> Vec<String> {
    let out = Command::new(LOOPHERD)
        .args(["install-allows", "--commands"])
        .output()
        .unwrap();
    stdout(&out)
        .trim()
        .split(", ")
        .flat_map(|command| {
            [
                format!("Bash(loopherd {command})"),
                format!("Bash(loopherd {command} *)"),
            ]
        })
        .collect()
}

#[test]
fn adds_the_rules_backs_up_and_records_what_it_added() {
    let sandbox = Sandbox::new();
    sandbox.write_settings(json!({"permissions": {"allow": ["Read"]}}));

    let out = sandbox.loopherd(&[]);

    let mut expected = vec!["Read".to_string()];
    expected.extend(all_rules());
    assert_eq!(sandbox.allow(), expected);
    assert_eq!(sandbox.recorded(), Some(all_rules()));
    assert!(stdout(&out).contains("backup "), "{}", stdout(&out));
    let settings = fs::read_to_string(sandbox.settings()).unwrap();
    assert!(!settings.contains("deny"), "{settings}");
}

#[test]
fn the_commands_are_the_leads_list_plus_the_shepherds() {
    let rules = all_rules();

    for command in [
        "feed",
        "add",
        "tell",
        "report",
        "status",
        "retire",
        "restart",
        "herd get",
        "--skill",
        "watch",
        "broker-restart",
        "lead",
        "spawn",
    ] {
        assert!(
            rules.contains(&format!("Bash(loopherd {command} *)")),
            "{command}"
        );
    }
}

#[test]
fn a_rule_the_human_had_is_neither_recorded_nor_removed() {
    let sandbox = Sandbox::new();
    sandbox.write_settings(json!({"permissions": {"allow": [FEED]}}));

    let out = sandbox.loopherd(&[]);
    sandbox.loopherd(&["--remove"]);

    assert!(stdout(&out).contains("as yours"), "{}", stdout(&out));
    assert_eq!(sandbox.allow(), vec![FEED.to_string()]);
    assert_eq!(sandbox.recorded(), None);
}

#[test]
fn an_update_adds_new_rules_and_drops_recorded_ones_no_longer_in_the_set() {
    let sandbox = Sandbox::new();
    let gone = "Bash(loopherd gone *)";
    let mut had: Vec<String> = all_rules().into_iter().filter(|r| r != FEED).collect();
    had.push(gone.into());
    sandbox.loopherd(&[]);
    sandbox.write_settings(json!({"permissions": {"allow": had}}));
    sandbox.set_recorded(&had);

    let out = sandbox.offer("update");

    let allow = sandbox.allow();
    assert!(allow.contains(&FEED.to_string()), "{allow:?}");
    assert!(!allow.contains(&gone.to_string()), "{allow:?}");
    let recorded = sandbox.recorded().unwrap();
    assert!(recorded.contains(&FEED.to_string()) && !recorded.contains(&gone.to_string()));
    assert!(
        stdout(&out).contains("added 1 allow rule "),
        "{}",
        stdout(&out)
    );
}

#[test]
fn an_update_leaves_out_a_recorded_rule_the_human_deleted() {
    let sandbox = Sandbox::new();
    sandbox.loopherd(&[]);
    let kept: Vec<String> = sandbox.allow().into_iter().filter(|r| r != FEED).collect();
    sandbox.write_settings(json!({"permissions": {"allow": kept}}));

    sandbox.offer("update");

    assert_eq!(sandbox.allow(), kept);
}

#[test]
fn an_update_where_the_offer_was_never_taken_changes_nothing_and_asks_nothing() {
    let sandbox = Sandbox::new();
    sandbox.write_settings(json!({"model": "x"}));

    let out = sandbox.offer("update");

    assert_eq!(stdout(&out), "");
    assert_eq!(sandbox.allow(), Vec::<String>::new());
    assert_eq!(sandbox.recorded(), None);
}

#[test]
fn remove_takes_out_only_recorded_rules_still_present() {
    let sandbox = Sandbox::new();
    sandbox.loopherd(&[]);
    let mut allow: Vec<String> = sandbox.allow().into_iter().filter(|r| r != FEED).collect();
    allow.push("Read".into());
    sandbox.write_settings(json!({"permissions": {"allow": allow}}));

    sandbox.loopherd(&["--remove"]);

    assert_eq!(sandbox.allow(), vec!["Read".to_string()]);
    assert_eq!(sandbox.recorded(), None);
}

#[test]
fn off_a_terminal_the_offer_is_skipped_naming_with_allows() {
    let sandbox = Sandbox::new();

    let out = sandbox.offer("ask");

    assert!(stdout(&out).contains("--with-allows"), "{}", stdout(&out));
    assert_eq!(sandbox.allow(), Vec::<String>::new());
}

#[test]
fn off_a_terminal_a_release_install_prints_its_own_skip() {
    let sandbox = Sandbox::new();
    let mut cmd = Command::new(EXTRAS);
    cmd.args(["offers", "no", "no", "no", "no", "ask", LOOPHERD])
        .arg(sandbox.settings())
        .env("LOOPHERD_EXTRAS_NO_TERMINAL", "run it again in a terminal")
        .stdin(Stdio::null());
    sandbox.env(&mut cmd);

    let out = cmd.output().unwrap();

    assert!(
        stdout(&out).contains("run it again in a terminal"),
        "{}",
        stdout(&out)
    );
    assert!(!stdout(&out).contains("--with-allows"), "{}", stdout(&out));
}

#[test]
fn yes_adds_them_asking_nothing() {
    let sandbox = Sandbox::new();

    sandbox.offer("yes");

    assert_eq!(sandbox.allow(), all_rules());
}

#[test]
fn on_a_terminal_the_question_names_the_commands_and_defaults_to_no() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.offer_on_terminal("\n") else {
        return;
    };

    assert!(out.contains("feed, add, tell"), "{out}");
    assert!(
        out.contains("broker-restart, lead, spawn, shepherd reply"),
        "{out}"
    );
    assert!(out.contains("[y/N]"), "{out}");
    assert!(
        out.contains("Project commands such as scripts/trello are yours to allow"),
        "{out}"
    );
    assert_eq!(sandbox.allow(), Vec::<String>::new());
    assert_eq!(sandbox.recorded(), None);
}

#[test]
fn on_a_terminal_yes_adds_them() {
    let sandbox = Sandbox::new();

    let Some(_) = sandbox.offer_on_terminal("y\n") else {
        return;
    };

    assert_eq!(sandbox.allow(), all_rules());
    assert_eq!(sandbox.recorded(), Some(all_rules()));
}

#[test]
fn rules_added_to_another_settings_file_never_remove_the_humans_own() {
    let sandbox = Sandbox::new();
    sandbox.write_settings(json!({"permissions": {"allow": [FEED]}}));
    let other = sandbox.dir.path().join("other/settings.json");
    let mut elsewhere = Command::new(LOOPHERD);
    elsewhere.args(["install-allows", "--settings"]).arg(&other);
    sandbox.env(&mut elsewhere);
    assert!(elsewhere.output().unwrap().status.success());

    let update = sandbox.offer("update");
    sandbox.loopherd(&["--remove"]);

    assert_eq!(stdout(&update), "");
    assert_eq!(sandbox.allow(), vec![FEED.to_string()]);
    let other: Value = serde_json::from_str(&fs::read_to_string(other).unwrap()).unwrap();
    assert_eq!(other["permissions"]["allow"], json!(all_rules()));
    assert!(sandbox.record().exists());
}
