//! `loopherd herd get|set|unset` through the binary.

mod fakes;
mod no_herdr;

use fakes::executable;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn herd(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("herd")
        .args(args)
        .env("LOOPHERD_CONFIG_DIR", config)
        .env("XDG_STATE_HOME", config.join("state"))
        .output()
        .unwrap()
}

fn out(output: &Output) -> (String, String, Option<i32>) {
    (
        String::from_utf8_lossy(&output.stdout).into(),
        String::from_utf8_lossy(&output.stderr).into(),
        output.status.code(),
    )
}

#[test]
fn herd_gets_sets_and_unsets_one_value() {
    let config = tempfile::tempdir().unwrap();
    let herds = config.path().join("herds");
    fs::create_dir(&herds).unwrap();
    let file = herds.join("h.toml");
    fs::write(&file, "repo = \"/r\" # where\n").unwrap();

    let ok = |stdout: &str| (stdout.to_string(), String::new(), Some(0));
    assert_eq!(
        out(&herd(config.path(), &["get", "h", "repo"])),
        ok("\"/r\"\n")
    );
    assert_eq!(
        out(&herd(config.path(), &["set", "h", "lead.prompt", "\"go\""])),
        ok("set lead.prompt = \"go\" in h\n")
    );
    assert_eq!(
        out(&herd(config.path(), &["set", "h", "lead.merge", "true"])),
        ok("set lead.merge = true in h\n")
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "repo = \"/r\" # where\n\n[lead]\nprompt = \"go\"\nmerge = true\n"
    );
    assert_eq!(
        out(&herd(config.path(), &["unset", "h", "lead.merge"])),
        ok("unset lead.merge in h\n")
    );
    assert_eq!(
        out(&herd(config.path(), &["unset", "h", "lead.merge"])),
        ok("lead.merge was not set in h\n")
    );
    assert_eq!(
        out(&herd(config.path(), &["get", "h", "lead.merge"])),
        (
            String::new(),
            "loopherd herd: lead.merge is not set in h\n".into(),
            Some(1)
        )
    );

    let (stdout, stderr, code) = out(&herd(config.path(), &["set", "h", "lead.prompt", "1"]));
    assert_eq!((stdout.as_str(), code), ("", Some(1)));
    assert!(stderr.starts_with("loopherd herd: refused, "), "{stderr}");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "repo = \"/r\" # where\n\n[lead]\nprompt = \"go\"\n"
    );
    let mut left: Vec<_> = fs::read_dir(&herds)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [".h.toml.lock", ".herds.lock", "h.toml"],
        "a temp file was left"
    );
}

/// `loopherd herd` with a stub `herdr` first on PATH: one that answers empty
/// agent and workspace lists, or with `up` false, fails every call.
fn herd_with_herdr(config: &Path, up: bool, args: &[&str]) -> Output {
    let bin = config.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let body = match up {
        true => concat!(
            "case \"$1 $2\" in\n",
            "  'agent list') echo '{\"result\": {\"agents\": []}}' ;;\n",
            "  'workspace list') echo '{\"result\": {\"workspaces\": []}}' ;;\n",
            "  *) echo \"unexpected herdr $*\" >&2; exit 1 ;;\n",
            "esac\n"
        ),
        false => "echo 'herdr: server not running' >&2; exit 1\n",
    };
    let shim = bin.join("herdr");
    executable(&shim, format!("#!/bin/sh\n{body}"));
    Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("herd")
        .args(args)
        .env("LOOPHERD_CONFIG_DIR", config)
        .env("XDG_STATE_HOME", config.join("state"))
        .env("PATH", fakes::path_with([bin]))
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        .output()
        .unwrap()
}

#[test]
fn herd_remove_deletes_a_finished_herd_and_its_ledger_entries() {
    let config = tempfile::tempdir().unwrap();
    let herds = config.path().join("herds");
    fs::create_dir(&herds).unwrap();
    fs::write(herds.join("old.toml"), "repo = \"/r\"\n").unwrap();
    let state = config.path().join("state/loopherd");
    fs::create_dir_all(&state).unwrap();
    let member = |name: &str, herd: &str| {
        serde_json::json!({
            "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-11-01T00:00:00Z", "herd": herd, "retired": true,
        })
    };
    let ledger = serde_json::json!({"a": member("a", "old"), "b": member("b", "live")});
    fs::write(state.join("ledger.json"), ledger.to_string()).unwrap();

    let (stdout, stderr, code) = out(&herd_with_herdr(config.path(), false, &["remove", "old"]));
    assert_eq!((stdout.as_str(), code), ("", Some(1)), "{stderr}");
    assert!(
        stderr.starts_with("loopherd herd: refused: can't ask herdr whether a's tab is closed: "),
        "{stderr}"
    );
    assert!(herds.join("old.toml").exists());

    let (stdout, stderr, code) = out(&herd_with_herdr(config.path(), true, &["remove", "old"]));

    assert_eq!((stderr.as_str(), code), ("", Some(0)), "{stdout}");
    assert_eq!(
        stdout,
        format!(
            "removed ledger entry a\nremoved {}\n",
            herds.join("old.toml").display()
        )
    );
    let left: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("ledger.json")).unwrap()).unwrap();
    let names: Vec<_> = left.as_object().unwrap().keys().cloned().collect();
    assert_eq!(names, ["b"]);

    let (_, stderr, code) = out(&herd_with_herdr(config.path(), true, &["remove", "old"]));
    assert_eq!(code, Some(1));
    assert!(
        stderr.starts_with("loopherd herd: no herd old: "),
        "{stderr}"
    );
}

#[test]
fn herd_rename_moves_a_finished_herd_so_only_the_new_name_shows() {
    let config = tempfile::tempdir().unwrap();
    let herds = config.path().join("herds");
    fs::create_dir(&herds).unwrap();
    fs::write(herds.join("old.toml"), "repo = \"/r\"\n").unwrap();
    let state = config.path().join("state/loopherd");
    fs::create_dir_all(&state).unwrap();
    let ledger = serde_json::json!({"a": {
        "name": "a", "pane_id": "w1:p1", "session_id": null, "repo": "/r",
        "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
        "created": "2026-11-01T00:00:00Z", "herd": "old", "retired": true,
    }});
    fs::write(state.join("ledger.json"), ledger.to_string()).unwrap();

    let (stdout, stderr, code) = out(&herd_with_herdr(
        config.path(),
        false,
        &["rename", "old", "new"],
    ));
    assert_eq!((stdout.as_str(), code), ("", Some(1)), "{stderr}");
    assert!(
        stderr.starts_with("loopherd herd: refused: can't ask herdr whether a's tab is closed: "),
        "{stderr}"
    );
    assert!(herds.join("old.toml").exists());

    let (stdout, stderr, code) = out(&herd_with_herdr(
        config.path(),
        true,
        &["rename", "old", "new"],
    ));

    assert_eq!((stderr.as_str(), code), ("", Some(0)), "{stdout}");
    assert!(
        stdout.contains("made old's runs new's in 1 ledger entry\nleft to you:\n"),
        "{stdout}"
    );
    for args in [&["herds"][..], &["status", "--all"]] {
        let shown = Command::new(env!("CARGO_BIN_EXE_loopherd"))
            .args(args)
            .env("LOOPHERD_CONFIG_DIR", config.path())
            .env("XDG_STATE_HOME", config.path().join("state"))
            .env("PATH", fakes::path_with([config.path().join("bin")]))
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF")
            .output()
            .unwrap();
        let (stdout, stderr, _) = out(&shown);
        assert!(stdout.contains("new"), "{args:?}: {stdout}{stderr}");
        assert!(!stdout.contains("old"), "{args:?}: {stdout}{stderr}");
    }
}

/// A rename waiting for another command's herd file lock has moved nothing,
/// so a paused herd whose rename is stopped there is still paused and whole.
#[cfg(unix)]
#[test]
fn herd_rename_stopped_while_it_waits_for_the_herds_lock_has_changed_nothing() {
    let config = tempfile::tempdir().unwrap();
    let herds = config.path().join("herds");
    fs::create_dir(&herds).unwrap();
    fs::write(herds.join("old.toml"), "repo = \"/r\"\n").unwrap();
    let state = config.path().join("state/loopherd");
    fs::create_dir_all(state.join("paused")).unwrap();
    let pause = r#"{"since":"2026-12-01T00:00:00Z","reason":null}"#;
    fs::write(state.join("paused/old"), pause).unwrap();
    let lock = fs::File::create(herds.join(".herds.lock")).unwrap();
    lock.try_lock().unwrap();

    let mut rename = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["herd", "rename", "old", "new"])
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("XDG_STATE_HOME", config.path().join("state"))
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        .spawn()
        .unwrap();
    // It takes the feed lock just before it waits.
    let feed = state.join("feed.lock");
    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !feed.exists() {
        assert!(std::time::Instant::now() < given_up, "never began");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(rename.try_wait().unwrap().is_none(), "it didn't wait");
    rename.kill().unwrap();
    rename.wait().unwrap();
    drop(lock);

    assert_eq!(fs::read_to_string(state.join("paused/old")).unwrap(), pause);
    assert!(!state.join("paused/new").exists());
    let again = herd_with_herdr(config.path(), true, &["rename", "old", "new"]);
    let (stdout, stderr, code) = out(&again);
    assert_eq!((stderr.as_str(), code), ("", Some(0)), "{stdout}");
    assert_eq!(fs::read_to_string(state.join("paused/new")).unwrap(), pause);
    assert!(!state.join("paused/old").exists());
}

#[test]
fn herd_set_help_lists_the_keys_by_table_and_get_and_unset_point_at_it() {
    let config = tempfile::tempdir().unwrap();
    let help = |action: &str| {
        let (stdout, stderr, code) = out(&herd(config.path(), &[action, "--help"]));
        assert_eq!((stderr.as_str(), code), ("", Some(0)), "herd {action}");
        stdout
    };

    let set = help("set");
    let usage = set.find("Usage: ").unwrap();
    let mut from = usage;
    for (table, key, kind) in [
        ("Top level", "repo", "string"),
        ("[queue]", "queue.max", "integer"),
        (
            "[template.<name>]",
            "template.<name>.params",
            "array of strings",
        ),
        ("[lead]", "lead.prompt_file", "string"),
        ("[lead] switches", "lead.merge", "boolean"),
        ("[worker]", "worker.sandbox", "string"),
    ] {
        let heading = from
            + set[from..]
                .find(&format!("\n{table}:"))
                .unwrap_or_else(|| panic!("no {table} after the one before it:\n{set}"));
        let section = set[heading..].trim_start().split("\n\n").next().unwrap();
        let row = section
            .lines()
            .find(|line| line.split_whitespace().next() == Some(key))
            .unwrap_or_else(|| panic!("no {key} under {table}:\n{set}"));
        let about = row.trim_start()[key.len()..]
            .trim_start()
            .strip_prefix(kind);
        assert!(about.is_some_and(|a| a.trim().len() > 10), "{row}");
        from = heading + 1;
    }
    let switches = set[set.find("\n[lead] switches:").unwrap()..].trim_start();
    let heading = switches.lines().next().unwrap();
    assert!(
        heading.contains("unset falls back to [lead_defaults] in config.toml, then off"),
        "{heading}"
    );
    assert!(
        set.ends_with("\n\nKeys in full: loopherd docs herd-file\n"),
        "{set}"
    );

    for action in ["get", "unset"] {
        let help = help(action);
        assert!(
            help.contains("Keys are those listed by `loopherd herd set --help`."),
            "{help}"
        );
    }
}
