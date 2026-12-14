//! `loopherd feed` through the binary.

#![cfg(unix)]

mod fakes;

use fakes::executable;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::Path;

fn write_herd(config: &Path, source: &str) {
    fs::create_dir(config.join("herds")).unwrap();
    fs::write(
        config.join("herds/prs.toml"),
        format!(
            "repo = \"/\"\n[template.pr]\nparams = [\"n\"]\nname = \"zpr-{{n}}\"\nprompt = \"go\"\n\
             [queue]\ntemplate = \"pr\"\nsource = {source:?}\nmax = 1\n"
        ),
    )
    .unwrap();
}

#[test]
fn dry_run_needs_no_herdr_and_leaves_state_untouched() {
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    write_herd(config.path(), "echo 1");
    // Only sh is on PATH, so any herdr call would fail.
    std::os::unix::fs::symlink("/bin/sh", bin.path().join("sh")).unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["feed", "prs", "--dry-run"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("PATH", bin.path())
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        .env_remove("HERDR_WORKSPACE_ID")
        .output()
        .unwrap();

    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "would add zpr-1 (template pr)\nprs: 0 would retire, 1 would add, 0 skipped, 0 errors\n"
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn dry_run_proceeds_while_a_real_run_holds_the_lock() {
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    write_herd(config.path(), "echo 1");
    fs::create_dir(state.path().join("loopherd")).unwrap();
    let held = File::create(state.path().join("loopherd/feed.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["feed", "prs", "--dry-run"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .output()
        .unwrap();

    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn feed_is_refused_while_another_run_holds_the_lock() {
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    fs::create_dir(config.path().join("herds")).unwrap();
    fs::write(
        config.path().join("herds/prs.toml"),
        "repo = \"/\"\n[template.pr]\nparams = [\"n\"]\nprompt = \"go\"\n\
         [queue]\ntemplate = \"pr\"\nsource = \"touch /nonexistent-source-ran\"\nmax = 1\n",
    )
    .unwrap();
    fs::create_dir(state.path().join("loopherd")).unwrap();
    let held = File::create(state.path().join("loopherd/feed.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["feed", "prs"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("PATH", "")
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "loopherd feed: feed, add or release already running; retry once it ends\n"
    );
    assert!(out.stdout.is_empty());
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn feed_exits_4_when_malformed_source_lines_are_its_only_errors() {
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    fs::create_dir(config.path().join("herds")).unwrap();
    fs::write(
        config.path().join("herds/prs.toml"),
        "repo = \"/\"\n[template.pr]\nparams = [\"n\"]\nprompt = \"go\"\n\
         [queue]\ntemplate = \"pr\"\nsource = \"printf '1 2\\\\n3\\\\n'\"\nmax = 5\n",
    )
    .unwrap();
    let shim = bin.path().join("herdr");
    executable(
        &shim,
        "#!/bin/sh\necho '{\"result\": {\"workspaces\": [], \"agents\": []}}'\n",
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["feed", "prs", "--dry-run"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("PATH", format!("{}:/usr/bin:/bin", bin.path().display()))
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "error: 1 2: template pr takes 1 param (n), got 2\n\
         would add pr-3 (template pr)\n\
         prs: 0 would retire, 1 would add, 0 skipped, 1 error\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(4));
}

#[test]
fn add_into_a_queue_herd_is_refused_while_feed_holds_the_lock() {
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    fs::create_dir(config.path().join("herds")).unwrap();
    fs::write(
        config.path().join("herds/prs.toml"),
        "repo = \"/\"\n[template.pr]\nparams = [\"n\"]\nprompt = \"go\"\n\
         [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 1\n",
    )
    .unwrap();
    fs::create_dir(state.path().join("loopherd")).unwrap();
    let held = File::create(state.path().join("loopherd/feed.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["add", "prs", "pr", "1"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("PATH", "")
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "loopherd add: feed, add or release already running; retry once it ends\n"
    );
    assert!(out.stdout.is_empty());
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn release_is_refused_while_a_feed_holds_the_lock() {
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    fs::create_dir(state.path().join("loopherd")).unwrap();
    let held = File::create(state.path().join("loopherd/feed.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["release", "zpr-1"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("PATH", "")
        .output()
        .unwrap();

    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "loopherd release: feed, add or release already running; retry once it ends\n"
    );
    assert!(out.stdout.is_empty());
    assert_eq!(out.status.code(), Some(1));
}
