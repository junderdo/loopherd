//! `loopherd shepherd claim` through the binary, with a `herdr` on PATH that
//! records every call and answers `agent rename` as it is told.
#![cfg(unix)]

mod fakes;
mod no_herdr;

use fakes::{executable, path_with};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// A herdr listing one unnamed agent in `w1:p1`, whose `agent rename`
/// answers `reply`, on stdout when it exits 0 and on stderr otherwise.
fn herdr(bin: &Path, reply: &str, code: i32) {
    let calls = bin.join("calls");
    let to = if code == 0 { "" } else { " >&2" };
    executable(
        &bin.join("herdr"),
        format!(
            "#!/bin/sh\necho \"$@\" >> {calls}\ncase \"$1 $2\" in\n\
             \"agent list\") echo '{{\"result\":{{\"agents\":[{{\"name\":null,\"pane_id\":\"w1:p1\",\
             \"tab_id\":\"w1:t1\",\"agent_status\":\"idle\"}}]}}}}' ;;\n\
             \"agent rename\") echo '{reply}'{to}; exit {code} ;;\n\
             *) exit 1 ;;\nesac\n",
            calls = calls.display(),
        ),
    );
}

fn claim(root: &Path, bin: &Path) -> Output {
    let herds = root.join("config/herds");
    fs::create_dir_all(&herds).unwrap();
    fs::write(herds.join("cards.toml"), "repo = \"/src/cards\"\n").unwrap();
    Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["shepherd", "claim"])
        .current_dir(root)
        .env("LOOPHERD_CONFIG_DIR", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("HERDR_PANE_ID", "w1:p1")
        .env_remove("HERDR_SOCKET_PATH")
        .env("PATH", path_with([bin]))
        .output()
        .unwrap()
}

#[test]
fn a_session_with_no_shepherd_key_anywhere_names_its_pane_shepherd() {
    let root = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    herdr(bin.path(), r#"{"result":{}}"#, 0);

    let out = claim(root.path(), bin.path());

    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "you are shepherd, over herd cards\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0));
    let calls = fs::read_to_string(bin.path().join("calls")).unwrap();
    assert!(
        calls.lines().any(|c| c == "agent rename w1:p1 shepherd"),
        "{calls}"
    );
}

#[test]
fn a_name_herdr_gives_another_agent_at_the_rename_stops_with_exit_5() {
    let root = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    herdr(
        bin.path(),
        r#"{"error":{"code":"agent_name_taken","message":"agent name shepherd is already used by pane w8:p5"}}"#,
        1,
    );

    let out = claim(root.path(), bin.path());

    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "herdr refused the name shepherd: agent name shepherd is already used by pane w8:p5; \
         another shepherd already runs there, so stop and tell the human\n"
    );
    assert_eq!(out.status.code(), Some(5));
}

#[test]
fn a_usage_error_exits_2_never_a_claims_own_codes() {
    let root = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["shepherd", "claim", "--split"])
        .env("LOOPHERD_CONFIG_DIR", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn outside_a_herdr_pane_it_refuses() {
    let root = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["shepherd", "claim"])
        .env("LOOPHERD_CONFIG_DIR", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap();

    assert!(
        String::from_utf8_lossy(&out.stderr).contains("$HERDR_PANE_ID is unset"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(out.status.code(), Some(0));
}
