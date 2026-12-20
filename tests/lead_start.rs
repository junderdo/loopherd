//! `loopherd lead` holds its herd's start lock while it starts the lead, so
//! the shepherd's watch counts the herd led before the lead is recorded.

mod fakes;

use std::fs::{self, File};

#[test]
fn a_lead_start_while_another_holds_the_herds_start_lock_is_refused_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    let herds = dir.path().join("config/herds");
    fs::create_dir_all(&herds).unwrap();
    let repo = dir.path().join("repo").display().to_string();
    let herd = format!("repo = {repo:?}\n[lead]\nprompt = \"go\"\n");
    fs::write(herds.join("h.toml"), herd).unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fakes::executable(
        &bin.join("herdr"),
        "#!/bin/sh\necho \"no herdr here\" >&2\nexit 1\n",
    );
    let reports = dir.path().join("state/loopherd/reports");
    fs::create_dir_all(&reports).unwrap();
    let starting = File::create(reports.join("lead-start-h.lock")).unwrap();
    assert!(starting.try_lock().is_ok());

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["lead", "h"])
        .env_clear()
        .envs(fakes::base_env())
        .env("PATH", fakes::path_with([&bin]))
        .env("HOME", dir.path().join("home"))
        .env("LOOPHERD_CONFIG_DIR", dir.path().join("config"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("another loopherd lead h may be starting"),
        "{stderr}"
    );
    assert!(!dir.path().join("config/sandbox").exists());
}
