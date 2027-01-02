//! Smoke test of loopherd against a real herdr over its named pipe on native
//! Windows (D248). Skipped unless `LOOPHERD_LIVE=1`; CI starts a throwaway
//! herdr server and names it with `HERDR_SESSION`.

#![cfg(windows)]

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::Value;

// The binary crate has no library target, so the subscriber is included whole.
#[allow(dead_code)]
#[path = "../src/herdr/events.rs"]
mod events;
mod no_herdr;

use events::{Pushed, SocketSubscriber, Subscriber, Subscription};

fn live_enabled() -> bool {
    let on = std::env::var("LOOPHERD_LIVE").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set LOOPHERD_LIVE=1 and HERDR_SESSION to a running herdr session");
    }
    on
}

fn herdr(args: &[&str]) -> Value {
    let out = Command::new("herdr").args(args).output().unwrap();
    assert!(out.status.success(), "herdr {args:?}: {}", stderr(&out));
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "herdr {args:?}: {e}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The marker path herdr names, which loopherd maps to its pipe.
fn socket() -> PathBuf {
    let status = herdr(&["status", "server", "--json"]);
    assert_eq!(status["running"], true, "{status}");
    status["socket"].as_str().unwrap().into()
}

#[test]
fn status_runs_against_herdr_over_its_pipe() {
    if !live_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("status")
        .env("LOOPHERD_CONFIG_DIR", dir.path().join("config"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn a_new_pane_reaches_the_event_subscriber_over_the_pipe() {
    if !live_enabled() {
        return;
    }
    let cwd = tempfile::tempdir().unwrap();
    let cwd = cwd.path().to_str().unwrap();
    let created = herdr(&[
        "workspace",
        "create",
        "--cwd",
        cwd,
        "--label",
        "lh-smoke",
        "--no-focus",
    ]);
    let workspace = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"))
        .to_string();

    let (tx, rx) = std::sync::mpsc::channel();
    let connection = SocketSubscriber::new(Some(socket()))
        .subscribe(
            &[Subscription::PaneCreated],
            Box::new(move |pushed| {
                let _ = tx.send(pushed);
            }),
        )
        .unwrap();
    herdr(&[
        "tab",
        "create",
        "--workspace",
        &workspace,
        "--cwd",
        cwd,
        "--no-focus",
    ]);
    let within = |secs| rx.recv_timeout(Duration::from_secs(secs));
    assert_eq!(within(10), Ok(Pushed::Event), "no pane.created event");

    drop(connection);
    while let Ok(pushed) = within(5) {
        if pushed == Pushed::Ended {
            return;
        }
    }
    panic!("closing the subscription never ended it");
}
