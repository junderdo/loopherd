//! Native Windows runs herds without leads (D248): the lead-only commands refuse,
//! paths not built for Windows yet say so, and install-hook, setup and doctor
//! run with their files in Windows's own places.

#![cfg(windows)]

use std::path::Path;
use std::process::{Command, Output, Stdio};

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

/// loopherd with only Windows's own dirs set, under `profile`, and no
/// console, so nothing waits on a question.
fn on_windows(profile: &Path, args: &[&str]) -> Output {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x8;
    Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(args)
        .creation_flags(DETACHED_PROCESS)
        .env("USERPROFILE", profile)
        .env("APPDATA", profile.join("AppData/Roaming"))
        .env("LOCALAPPDATA", profile.join("AppData/Local"))
        .env("PATH", path_with_loopherd())
        .env_remove("HOME")
        .env_remove("LOOPHERD_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("HERDR_PANE_ID")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// PATH with the binary under test's folder first, as an install leaves it.
fn path_with_loopherd() -> std::ffi::OsString {
    let exe = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let rest = std::env::var_os("PATH").unwrap_or_default();
    let dirs =
        std::iter::once(exe.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&rest));
    std::env::join_paths(dirs).unwrap()
}

fn succeeded(out: &Output) -> bool {
    out.status.success()
}

#[test]
fn install_hook_writes_bash_hooks_and_the_skill_junction_in_the_profile() {
    let profile = tempfile::tempdir().unwrap();

    let out = on_windows(profile.path(), &["install-hook"]);

    assert!(succeeded(&out), "{}", String::from_utf8_lossy(&out.stderr));
    let settings = std::fs::read_to_string(profile.path().join(".claude/settings.json")).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
    let stop = &settings["hooks"]["Stop"][0]["hooks"][0];
    assert_eq!(stop["shell"], "bash");
    let command = stop["command"].as_str().unwrap();
    assert!(
        command.ends_with("/loopherd.exe' stop-hook || true") && !command.contains('\\'),
        "{command}"
    );
    let skill = profile.path().join(".claude/skills/loopherd");
    assert!(std::fs::symlink_metadata(&skill).unwrap().is_symlink());
    assert!(skill.join("SKILL.md").is_file());
}

#[test]
fn setup_writes_its_config_under_appdata() {
    let profile = tempfile::tempdir().unwrap();

    let out = on_windows(profile.path(), &["setup", "--context", "window=1000000"]);

    assert!(succeeded(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        profile
            .path()
            .join("AppData/Roaming/loopherd/config.toml")
            .is_file()
    );
}

#[test]
fn doctor_runs_and_states_there_is_no_sandbox() {
    let profile = tempfile::tempdir().unwrap();
    on_windows(profile.path(), &["install-hook"]);

    let out = on_windows(profile.path(), &["doctor", "--verbose"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    // 1 is a failing check, such as herdr missing; 2 is doctor itself failing.
    assert_ne!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("ok hook binary: hooks call "), "{stdout}");
    assert!(
        stdout.contains(
            "info sandbox: no Claude Code sandbox on native Windows; members run with your \
             credentials"
        ),
        "{stdout}"
    );
}
