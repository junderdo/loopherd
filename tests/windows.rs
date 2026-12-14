//! Native Windows runs herds without leads (D248): the lead-only commands refuse,
//! and paths not built for Windows yet say so.

#![cfg(windows)]

use std::process::{Command, Output};

fn loopherd(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(args)
        .env("LOOPHERD_CONFIG_DIR", dir.path().join("config"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env("HOME", dir.path())
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap()
}

#[test]
fn the_lead_only_commands_refuse_naming_the_decision() {
    for args in [
        &["lead", "h"][..],
        &["broker", "lead-h"],
        &["broker-restart", "lead-h"],
        &["restart", "--self"],
        &["restart-wait", "lh-1"],
    ] {
        let out = loopherd(args);

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(
            stderr.contains("isn't available on native Windows") && stderr.contains("(D248)"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn the_routed_commands_say_reading_a_process_is_unsupported() {
    for args in [
        &["feed", "h"][..],
        &["tell", "lh-1", "hi"],
        &["prompt", "lh-1"],
        &["gate", "HEAD"],
    ] {
        let out = loopherd(args);

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(
            stderr.contains("reading this process's start time isn't supported on Windows yet"),
            "{args:?}: {stderr}"
        );
    }
}
