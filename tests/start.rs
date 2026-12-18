//! `loopherd start` and the bare `loopherd` that points to it, through the binary.

use std::process::Command;

#[test]
fn bare_loopherd_is_a_usage_error_naming_loopherd_start() {
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("new here? run `loopherd start`"),
        "{stderr}"
    );
}

#[test]
fn start_outside_a_repo_says_to_run_it_in_one() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("start")
        .current_dir(dir.path())
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env("LOOPHERD_CONFIG_DIR", dir.path().join("config"))
        .env("GIT_CEILING_DIRECTORIES", dir.path())
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run `loopherd start` inside your repo's checkout"),
        "{stderr}"
    );
}
