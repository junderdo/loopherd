//! `loopherd authority pair|join|devices|revoke` through the binary, against a running `serve`.

mod common;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::Value;

/// A machine: its own config and state dirs.
struct Machine(tempfile::TempDir);

impl Machine {
    fn new() -> Self {
        Machine(tempfile::tempdir().unwrap())
    }

    fn config(&self) -> PathBuf {
        self.0.path().join("config")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        command
            .arg("authority")
            .args(args)
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.0.path().join("state"))
            .env("USER", "dana")
            .env("USERNAME", "dana");
        command
    }

    fn run(&self, args: &[&str], stdin: &str) -> (String, String, Option<i32>) {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        common::feed_stdin(child.stdin.take().unwrap(), stdin.as_bytes());
        let output = child.wait_with_output().unwrap();
        (
            String::from_utf8_lossy(&output.stdout).into(),
            String::from_utf8_lossy(&output.stderr).into(),
            output.status.code(),
        )
    }
}

/// A running `serve`, stopped when dropped.
struct Served(Child);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(desktop: &Machine) -> (Served, String) {
    let mut child = desktop
        .command(&["serve", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let addr = line
        .strip_prefix("serving herd logs on ")
        .and_then(|rest| rest.split(',').next())
        .unwrap_or_else(|| panic!("{line}"))
        .to_string();
    (Served(child), format!("https://{addr}"))
}

fn code_in(said: &str) -> String {
    said.split_whitespace()
        .map(|word| word.trim_end_matches(','))
        .find(|word| {
            let groups: Vec<&str> = word.split('-').collect();
            groups.len() == 4 && groups.iter().all(|g| g.len() == 4)
        })
        .unwrap_or_else(|| panic!("no code in {said}"))
        .to_string()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_laptop_pairs_joins_is_listed_and_is_revoked() {
    let desktop = Machine::new();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);

    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    let pairing_code = code_in(&said);
    assert!(said.contains("10 minutes"), "{said}");
    let pairing = desktop.config().join("authority/pairing.json");
    let pending = std::fs::read_to_string(&pairing).unwrap();
    assert!(
        !pending.contains(&pairing_code.replace('-', "")),
        "{pending}"
    );
    let pending = read_json(&pairing);
    let keys: Vec<&String> = pending.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["code_sha256", "expires_at", "person"]);

    let (said, err, code) = laptop.run(
        &["join", &url, "--device", "laptop"],
        &format!("{pairing_code}\n"),
    );
    assert_eq!(code, Some(0), "{said}{err}");
    assert!(said.contains(&format!("joined {url} as laptop")), "{said}");
    let client = read_json(&laptop.config().join("authority/client.json"));
    assert_eq!(client["device"], "laptop");
    let config = std::fs::read_to_string(laptop.config().join("config.toml")).unwrap();
    assert_eq!(config, format!("authority = \"{url}\"\n"));
    assert!(!pairing.exists());

    let (said, err, code) = desktop.run(&["devices"], "");
    assert_eq!(code, Some(0), "{err}");
    let line = said.lines().next().unwrap_or_default();
    assert!(line.starts_with("laptop  dana  paired 20"), "{said}");

    assert_eq!(
        desktop.run(&["revoke", "laptop"], ""),
        ("revoked laptop\n".into(), String::new(), Some(0))
    );
    assert_eq!(
        desktop.run(&["devices"], ""),
        ("no paired devices\n".into(), String::new(), Some(0))
    );
    let (_, err, code) = desktop.run(&["revoke", "laptop"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("no paired device named laptop"), "{err}");
}

fn join(desktop: &Machine, url: &str, person: Option<&str>, device: &str) {
    let mut args = vec!["pair"];
    args.extend(person.iter().flat_map(|p| ["--person", p]));
    let (said, err, code) = desktop.run(&args, "");
    assert_eq!(code, Some(0), "{err}");
    let laptop = Machine::new();
    let (said, err, code) = laptop.run(
        &["join", url, "--device", device],
        &format!("{}\n", code_in(&said)),
    );
    assert_eq!(code, Some(0), "{said}{err}");
}

#[test]
fn pair_for_a_person_lists_them_with_their_role_github_login_and_devices() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let (said, _, _) = desktop.run(&["pair", "--person", "alice"], "");
    assert!(said.contains("for alice (operator)"), "{said}");
    join(&desktop, &url, Some("alice"), "alice-phone");
    join(&desktop, &url, None, "desk");
    let (said, err, code) = desktop.run(
        &[
            "people", "set", "alice", "--role", "owner", "--github", "alice-gh",
        ],
        "",
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said, "alice  owner  github alice-gh\n");

    let (said, err, code) = desktop.run(&["people"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        said,
        "dana  owner  devices desk\nalice  owner  github alice-gh  devices alice-phone\n"
    );
}

#[test]
fn serve_moves_devices_from_before_people_to_an_owner_named_from_user_once() {
    let desktop = Machine::new();
    let authority = desktop.config().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let devices = r#"{"devices": [{"name": "laptop", "token_sha256": "00", "paired_at": "2026-12-01T00:00:00Z"}]}"#;
    std::fs::write(authority.join("devices.json"), devices).unwrap();
    drop(serve(&desktop));
    drop(serve(&desktop));
    let (said, err, code) = desktop.run(&["people"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said, "dana  owner  devices laptop\n");
}

#[test]
fn remove_person_revokes_their_devices_and_is_refused_for_a_keeper_or_the_last_owner() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    join(&desktop, &url, Some("alice"), "alice-phone");
    let herds = desktop.config().join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    std::fs::write(
        herds.join("alpha.toml"),
        "repo = \"/r\"\nkeeper = \"alice\"\n",
    )
    .unwrap();
    std::fs::write(
        herds.join("beta.toml"),
        "repo = \"/r\"\nkeeper = \"alice\"\n",
    )
    .unwrap();

    let (_, err, code) = desktop.run(&["remove-person", "alice"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("alice keeps alpha, beta"), "{err}");
    let (_, err, code) = desktop.run(&["remove-person", "dana"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("dana is the authority's last owner"), "{err}");

    std::fs::remove_file(herds.join("alpha.toml")).unwrap();
    std::fs::remove_file(herds.join("beta.toml")).unwrap();
    let (said, err, code) = desktop.run(&["remove-person", "alice"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said, "removed alice, revoked alice-phone\n");
    let (said, _, _) = desktop.run(&["people"], "");
    let alice = said.lines().find(|l| l.starts_with("alice")).unwrap();
    assert!(alice.starts_with("alice  operator  removed 20"), "{said}");
    let (said, _, _) = desktop.run(&["devices"], "");
    assert!(!said.contains("alice-phone"), "{said}");
}
