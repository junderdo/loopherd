//! A joined machine runs its own members of the authority's herds in its own
//! herdr, and queues their writes for the authority as host verbs.

mod brokers;
mod common;
mod fakes;
mod no_herdr;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use brokers::Broker;
use common::feed_stdin;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// No resolver answers `.invalid` (RFC 2606), so no test reaches a real host.
const URL: &str = "https://desktop.invalid:7443";

const HERDR: &str = r#"#!/bin/sh
case "$1 $2" in
  "status server") echo '{"status": "running", "socket": "/run/laptop/herdr.sock"}' ;;
  "agent list") echo '{"result": {"agents": []}}' ;;
  "pane list") echo '{"result": {"panes": []}}' ;;
  "tab list") echo '{"result": {"tabs": [{"tab_id": "w1:t1", "workspace_id": "w1", "label": "ws"}]}}' ;;
  "workspace list") echo '{"result": {"workspaces": [{"workspace_id": "w1", "label": "ws"}]}}' ;;
  "tab create") echo '{"result": {"tab": {"tab_id": "w1:t1"}, "root_pane": {"pane_id": "w1:p1"}}}' ;;
  "pane process-info") echo '{"result": {"process_info": {"shell_pid": 7, "foreground_process_group_id": 7, "foreground_processes": [{"pid": 7}]}}}' ;;
  "pane read") echo '$' ;;
  "agent start") echo '{"result": {"agent": {"name": "a", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": null}}}' ;;
  "agent get") echo '{"result": {"agent": {"name": "a", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": {"value": "s1"}}}}' ;;
  *) echo '{"result": {}}' ;;
esac
"#;

/// A laptop joined to the desktop at [`URL`] as `laptop`, holding the fold
/// of herd `alpha` as its last sync left it, with herdr faked.
struct Laptop {
    root: tempfile::TempDir,
}

impl Laptop {
    fn new(desktop_members: Value) -> Laptop {
        Laptop::with_herd(desktop_members, "")
    }

    /// Like [`Laptop::new`], with `rest` ending herd `alpha`'s file.
    fn with_herd(desktop_members: Value, rest: &str) -> Laptop {
        let laptop = Laptop {
            root: tempfile::tempdir().unwrap(),
        };
        let config = laptop.config();
        fs::create_dir_all(config.join("authority")).unwrap();
        fs::write(
            config.join("config.toml"),
            format!("authority = {URL:?}\nhost = \"laptop\"\n"),
        )
        .unwrap();
        let mut pairing = json!({"url": URL, "device": "laptop"});
        fs::write(config.join("authority/client.json"), pairing.to_string()).unwrap();
        pairing["token"] = json!("t");
        fs::create_dir(config.join("authority/private")).unwrap();
        let token = config.join("authority/private/token.json");
        fs::write(token, pairing.to_string()).unwrap();
        fs::create_dir_all(laptop.repo()).unwrap();
        fs::create_dir_all(laptop.bin()).unwrap();
        fakes::executable(&laptop.bin().join("herdr"), HERDR);

        let repo = laptop.repo().display().to_string().replace('\\', "/");
        let definition = format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
             prompt_file = \"~/prompts/pr.md\"\n[queue]\ntemplate = \"pr\"\nsource = \"true\"\n\
             max = 1\n[worker]\nsandbox = \"off\"\n{rest}"
        );
        let state = json!({
            "herd": {"definition": definition, "prompts": {"~/prompts/pr.md": "work on pr {n}"}},
            "ledger": desktop_members,
            "mailboxes": {}, "marks": {}, "paused": null, "gates": [], "handoffs": {}, "panes": {},
        });
        let key: [u8; 32] = Sha256::digest(URL).into();
        let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        let cursors = laptop.state().join("authority/cursors").join(prefix);
        fs::create_dir_all(&cursors).unwrap();
        let synced = json!({"cursor": 5, "state": state});
        fs::write(cursors.join("alpha"), synced.to_string()).unwrap();
        laptop
    }

    /// Marks the fold as a finished sync leaves it, so listings show it with the authority down.
    fn synced(self) -> Laptop {
        let key: [u8; 32] = Sha256::digest(URL).into();
        let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        let synced = self.state().join("authority/synced");
        fs::create_dir_all(&synced).unwrap();
        fs::write(synced.join(prefix), "2026-12-19T10:00:00Z").unwrap();
        self
    }

    /// The fold of herd `alpha` as a later sync leaves it, with `members`.
    fn sync_members(&self, members: Value) {
        let key: [u8; 32] = Sha256::digest(URL).into();
        let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        let path = self.state().join("authority/cursors").join(prefix);
        let path = path.join("alpha");
        let mut synced: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        synced["state"]["ledger"] = members;
        fs::write(path, synced.to_string()).unwrap();
    }

    /// Marks herd `alpha` as published by `device`, as a sync that read its
    /// log does, on an authority another machine serves when `self_hosted`.
    fn published_by(self, device: &str, self_hosted: bool) -> Laptop {
        let key: [u8; 32] = Sha256::digest(URL).into();
        let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        let path = self.state().join("authority/cursors").join(prefix);
        let path = path.join("alpha");
        let mut synced: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        synced["publisher"] = json!({"device": device});
        synced["self_hosted"] = json!(self_hosted);
        fs::write(path, synced.to_string()).unwrap();
        self
    }

    /// Makes the herd's repo a checkout with one commit, on an origin of its own.
    fn make_repo_with_origin(&self) {
        let origin = self.root.path().join("origin.git");
        let origin = origin.display().to_string();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(self.repo())
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        git(&["init", "-q", "--bare", "-b", "main", &origin]);
        git(&["init", "-q", "-b", "main"]);
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(&[&id[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat());
        git(&["remote", "add", "origin", &origin]);
        git(&["push", "-q", "-u", "origin", "main"]);
    }

    /// Writes a herd file for `herd` on this machine, `rest` ending it.
    fn define(&self, herd: &str, rest: &str) {
        let herds = self.config().join("herds");
        fs::create_dir_all(&herds).unwrap();
        let repo = self.repo().display().to_string().replace('\\', "/");
        let definition = format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
             prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\nsource = \"true\"\n\
             max = 1\n[worker]\nsandbox = \"off\"\n{rest}"
        );
        fs::write(herds.join(format!("{herd}.toml")), definition).unwrap();
    }

    /// Defines `herd` here and lists it in `[shared]`.
    fn share(&self, herd: &str) {
        self.define(herd, "");
        let config = self.config().join("config.toml");
        let joined = fs::read_to_string(&config).unwrap();
        let shared = format!("{joined}[shared]\n{herd} = \"2026-12-27T10:00:00Z\"\n");
        fs::write(config, shared).unwrap();
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state/loopherd")
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    fn bin(&self) -> PathBuf {
        self.root.path().join("bin")
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        self.run_in(&[], args, stdin)
    }

    fn run_in(&self, env: &[(&str, &str)], args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .loopherd()
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        feed_stdin(child.stdin.take().unwrap(), stdin.as_bytes());
        let (ended, end) = mpsc::channel();
        std::thread::spawn(move || ended.send(child.wait_with_output()));
        // Under nextest's own limit, whose report can't say which command hung.
        match end.recv_timeout(Duration::from_secs(120)) {
            Ok(out) => out.unwrap(),
            Err(_) => panic!("{args:?} was still running after 120s"),
        }
    }

    fn loopherd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        command
            .env_clear()
            .envs(fakes::base_env())
            .env("HOME", self.root.path())
            // Windows takes the home from USERPROFILE, the real one.
            .env("CLAUDE_CONFIG_DIR", self.root.path().join(".claude"))
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("HERDR_SOCKET_PATH", "/run/laptop/herdr.sock")
            .env("PATH", fakes::path_with([self.bin()]));
        command
    }

    fn ledger(&self) -> Value {
        serde_json::from_slice(&fs::read(self.state().join("ledger.json")).unwrap()).unwrap()
    }

    /// Every file on this machine and its bytes: loopherd's state and config,
    /// and the home and repo beside them.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let paths = files_under(self.root.path().to_path_buf()).into_iter();
        paths
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect()
    }

    /// The files written, added or removed since [`Laptop::files`] gave `before`.
    fn changed_since(&self, before: &BTreeMap<PathBuf, Vec<u8>>) -> Vec<PathBuf> {
        let now = self.files();
        let paths = before
            .keys()
            .chain(now.keys().filter(|p| !before.contains_key(*p)));
        paths
            .filter(|path| before.get(*path) != now.get(*path))
            .cloned()
            .collect()
    }

    /// The files under the state dir named for `member`.
    fn files_of(&self, member: &str) -> Vec<PathBuf> {
        let named = |path: &PathBuf| {
            let name = path.file_name().unwrap().to_string_lossy();
            path.starts_with(self.state()) && name.starts_with(member)
        };
        self.files().into_keys().filter(named).collect()
    }

    fn mailbox(&self, member: &str) -> String {
        let mailbox = self.state().join("reports").join(member);
        fs::read_to_string(mailbox.join("mailbox.jsonl")).unwrap_or_default()
    }

    fn outbox(&self) -> Vec<Value> {
        let path = self.state().join("authority/outbox/alpha.jsonl");
        let text = fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

/// Keeps everyone out of `laptop`'s token, as a sandboxed member's Bash is.
#[cfg(unix)]
fn hide_token(laptop: &Laptop) {
    use std::os::unix::fs::PermissionsExt;
    let token = laptop.config().join("authority/private/token.json");
    fs::set_permissions(token, fs::Permissions::from_mode(0o000)).unwrap();
}

fn succeeded(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(0), "{err}");
    err
}

fn desktop_member(name: &str) -> Value {
    json!({
        name: {
            "name": name, "pane_id": "w1:p1", "session_id": "s9", "repo": "/src/app",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-18T09:00:00Z", "herd": "alpha", "template": "pr",
            "socket": "/run/desktop/herdr.sock",
        }
    })
}

fn verbs(lines: &[Value]) -> Vec<(&str, &str)> {
    lines
        .iter()
        .map(|line| {
            let body = &line["body"];
            assert_eq!(body["kind"], "request", "{line}");
            (
                body["verb"].as_str().unwrap(),
                body["member"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_joined_machine_adds_a_worker_in_its_own_herdr_and_queues_its_writes() {
    let laptop = Laptop::new(json!({}));

    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));

    let ledger = laptop.ledger();
    assert_eq!(ledger["pr-7"]["host"], "laptop", "{ledger}");
    assert_eq!(ledger["pr-7"]["prompt"], "work on pr 7", "{ledger}");
    let queued = laptop.outbox();
    assert_eq!(
        verbs(&queued),
        [("member_set", "pr-7"), ("mailbox_append", "pr-7")]
    );
    assert_eq!(queued[0]["body"]["record"], ledger["pr-7"]);
    assert_eq!(queued[1]["body"]["index"], 0);
    let ids: Vec<&str> = queued
        .iter()
        .map(|l| l["write_id"].as_str().unwrap())
        .collect();
    let random = ids[0]
        .strip_prefix("laptop-")
        .and_then(|rest| rest.strip_suffix("-1"))
        .unwrap_or_else(|| panic!("{ids:?}"));
    assert!(!random.is_empty() && !random.contains('-'), "{ids:?}");
    assert_eq!(ids[1], format!("laptop-{random}-2"));

    succeeded(&laptop.run(&["report", "--as", "pr-7", "--kind", "done", "merged"], ""));
    let queued = laptop.outbox();
    assert_eq!(queued.len(), 3, "{queued:?}");
    assert_eq!(verbs(&queued[2..]), [("mailbox_append", "pr-7")]);
    assert_eq!(queued[2]["body"]["index"], 1);
    assert_eq!(queued[2]["body"]["entry"]["text"], "merged");
    assert_eq!(queued[2]["write_id"], format!("laptop-{random}-3"));

    succeeded(&laptop.run(&["session-hook"], r#"{"session_id": "s0", "cwd": "/"}"#));
    assert_eq!(laptop.outbox().len(), 3);
}

#[test]
fn a_joined_machine_retires_and_releases_its_own_worker_and_queues_its_writes() {
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let added = laptop.outbox().len();

    succeeded(&laptop.run(&["retire", "pr-7"], ""));

    assert_eq!(laptop.ledger()["pr-7"]["retired"], true);
    let queued = laptop.outbox();
    assert_eq!(verbs(&queued[added..]), [("member_set", "pr-7")]);
    assert_eq!(queued[added]["body"]["record"]["retired"], true);

    succeeded(&laptop.run(&["release", "pr-7"], ""));

    assert_eq!(laptop.ledger()["pr-7"]["outcome"], "released");
    let queued = laptop.outbox();
    assert_eq!(verbs(&queued[added + 1..])[0], ("member_set", "pr-7"));
    assert_eq!(queued[added + 1]["body"]["record"]["outcome"], "released");
}

#[test]
fn retire_release_and_revive_of_a_desktop_member_refuse_naming_its_host() {
    let laptop = Laptop::new(desktop_member("pr-1"));

    for args in [
        &["retire", "pr-1"][..],
        &["release", "pr-1"],
        &["revive", "--name", "pr-1"],
    ] {
        let out = laptop.run(args, "");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("pr-1 runs on desktop.invalid; run it there"),
            "{args:?}: {err}"
        );
    }
    assert!(!laptop.state().join("ledger.json").exists());
    assert_eq!(laptop.outbox(), Vec::<Value>::new());
}

#[test]
fn a_desktop_member_from_the_fold_holds_its_name_but_no_slot_here() {
    let laptop = Laptop::new(desktop_member("pr-1"));

    let err = succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    assert!(!err.contains("past its queue max"), "{err}");
    assert!(laptop.ledger()["pr-1"].is_null());

    let out = laptop.run(&["add", "alpha", "pr", "1"], "");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("pr-1 runs on desktop.invalid"), "{err}");
    assert!(laptop.ledger()["pr-1"].is_null());
    let members: Vec<_> = verbs(&laptop.outbox())
        .into_iter()
        .map(|(_, member)| member.to_string())
        .collect();
    assert!(members.iter().all(|m| m == "pr-7"), "{members:?}");
}

/// A laptop that retired its own `pr-1`, whose name the desktop then reused.
fn laptop_whose_retired_name_the_desktop_reused() -> Laptop {
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "1"], ""));
    succeeded(&laptop.run(&["retire", "pr-1"], ""));
    laptop.sync_members(desktop_member("pr-1"));
    laptop
}

#[test]
fn a_name_the_desktop_reused_is_refused_before_a_tab_is_created() {
    let laptop = laptop_whose_retired_name_the_desktop_reused();
    let calls = laptop.root.path().join("herdr-calls");
    let logging = format!("#!/bin/sh\necho \"$1 $2\" >> '{}'\n", calls.display());
    fakes::executable(
        &laptop.bin().join("herdr"),
        HERDR.replacen("#!/bin/sh\n", &logging, 1),
    );
    let ledger = laptop.ledger();

    let out = laptop.run(&["add", "alpha", "pr", "1"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let calls = fs::read_to_string(calls).unwrap_or_default();
    assert!(!calls.contains("tab create"), "{calls}");
    assert!(err.contains("pr-1 runs on desktop.invalid"), "{err}");
    assert_eq!(laptop.ledger(), ledger);
}

#[test]
fn a_name_the_desktop_reused_is_read_as_the_desktops_member() {
    let laptop = laptop_whose_retired_name_the_desktop_reused();

    for args in [&["read", "pr-1"][..], &["retire", "pr-1"]] {
        let out = laptop.run(args, "");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("pr-1 runs on desktop.invalid"),
            "{args:?}: {err}"
        );
    }
}

#[test]
fn a_name_the_desktop_reused_queues_no_write_for_the_desktops_member() {
    let laptop = laptop_whose_retired_name_the_desktop_reused();
    let before = laptop.outbox().len();

    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));

    assert_eq!(
        verbs(&laptop.outbox()[before..]),
        [("member_set", "pr-7"), ("mailbox_append", "pr-7")]
    );
}

#[test]
fn add_and_lead_refuse_for_a_herd_another_device_publishes_to_a_serve() {
    let lead = "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n";
    let laptop = Laptop::with_herd(json!({}), lead).published_by("alices-laptop", true);

    for args in [
        &["add", "alpha", "pr", "7"][..],
        &["add", "alpha", "pr", "7", "--host", "alices-laptop"],
        &["add", "alpha", "pr", "7", "--dry-run"],
        &["lead", "alpha"],
        &["lead", "alpha", "--dry-run"],
    ] {
        let out = laptop.run(args, "");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert_eq!(
            err, "alpha is hosted on alices-laptop; its members run there\n",
            "{args:?}"
        );
    }
    assert!(!laptop.state().join("ledger.json").exists());
    assert_eq!(laptop.outbox(), Vec::<Value>::new());
}

#[test]
fn on_a_cloud_authority_add_and_lead_start_members_here_of_a_herd_another_device_publishes() {
    let lead = "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n";
    let laptop = Laptop::with_herd(json!({}), lead).published_by("alices-laptop", false);

    succeeded(&laptop.run(&["lead", "alpha", "--dry-run"], ""));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));

    assert_eq!(laptop.ledger()["pr-7"]["host"], "laptop");
    let queued = laptop.outbox();
    assert!(
        verbs(&queued).contains(&("member_set", "pr-7")),
        "{queued:?}"
    );
}

#[test]
fn a_spawn_without_a_herd_on_a_joined_machine_queues_nothing() {
    let laptop = Laptop::new(json!({}));
    let repo = laptop.repo().display().to_string();

    let args = [
        "spawn",
        "--name",
        "solo",
        "--workspace",
        "ws",
        "--repo",
        &repo,
    ];
    succeeded(&laptop.run(&args, ""));

    assert_eq!(laptop.ledger()["solo"]["host"], "laptop");
    let outbox = laptop.state().join("authority/outbox");
    let queued = fs::read_dir(outbox).into_iter().flatten().flatten();
    let names: Vec<_> = queued.map(|e| e.file_name()).collect();
    assert!(
        names
            .iter()
            .all(|n| !n.to_string_lossy().ends_with(".jsonl")),
        "{names:?}"
    );
}

#[test]
fn a_hook_or_report_in_a_pane_the_desktops_member_also_has_writes_nothing_for_it() {
    let mut member = desktop_member("pr-1");
    member["pr-1"]["pane_id"] = json!("w1:p2");
    member["pr-1"]["socket"] = json!("/run/laptop/herdr.sock");
    let laptop = Laptop::new(member);
    let pane = [("HERDR_PANE_ID", "w1:p2")];

    let out = laptop.run_in(&pane, &["report", "--kind", "done", "merged"], "");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("pane w1:p2 of /run/laptop/herdr.sock is not a member"),
        "{err}"
    );
    let out = laptop.run(&["report", "--as", "pr-1", "--kind", "done", "merged"], "");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("pr-1 is not in the ledger"), "{err}");
    let stop = r#"{"session_id": "s9", "stop_hook_active": false}"#;
    succeeded(&laptop.run_in(&pane, &["stop-hook"], stop));
    succeeded(&laptop.run_in(
        &pane,
        &["session-hook"],
        r#"{"session_id": "s9", "cwd": "/"}"#,
    ));

    assert_eq!(laptop.files_of("pr-1"), Vec::<PathBuf>::new());
    assert_eq!(laptop.outbox(), Vec::<Value>::new());
}

#[cfg(unix)] // no sandbox hides the token on Windows
#[test]
fn a_member_that_cant_read_the_token_still_reports_hands_off_and_runs_its_hooks() {
    let hosted = format!("host = \"laptop\"\n[authority]\nurl = {URL:?}\n");
    let joined = format!("authority = {URL:?}\nhost = \"laptop\"\n");
    for config in [joined, hosted] {
        let laptop = Laptop::new(json!({}));
        succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
        fs::write(laptop.config().join("config.toml"), &config).unwrap();
        hide_token(&laptop);
        let pane = [("HERDR_PANE_ID", "w1:p1")];

        let reported = laptop.run_in(&pane, &["report", "--kind", "note", "half done"], "");
        let handed_off = laptop.run_in(&pane, &["handoff"], "step 3\n");
        let stop = r#"{"session_id": "s1", "stop_hook_active": false}"#;
        let stopped = laptop.run_in(&pane, &["stop-hook"], stop);
        let session = r#"{"session_id": "s1", "cwd": "/", "source": "startup"}"#;
        let started = laptop.run_in(&pane, &["session-hook"], session);

        for out in [&reported, &handed_off, &stopped, &started] {
            assert_eq!(succeeded(out), "", "{config}");
        }
        let mailbox = laptop.state().join("reports/pr-7/mailbox.jsonl");
        let mailbox = fs::read_to_string(mailbox).unwrap();
        assert!(mailbox.contains("half done"), "{config}: {mailbox}");
        assert!(mailbox.contains(r#""kind":"stop""#), "{config}: {mailbox}");
        let handoff = laptop.state().join("handoffs/pr-7/handoff.md");
        assert_eq!(fs::read_to_string(handoff).unwrap(), "step 3\n", "{config}");
    }
}

/// What Claude Code's sandbox sets for the commands it runs, and not for hooks.
#[cfg(unix)]
const IN_SANDBOX: (&str, &str) = ("SANDBOX_RUNTIME", "1");

/// Closes `laptop`'s outbox to writes while `closed`, as a member's sandbox does.
#[cfg(unix)]
fn close_outbox(laptop: &Laptop, closed: bool) {
    use std::os::unix::fs::PermissionsExt;
    let outbox = laptop.state().join("authority/outbox");
    let set = |path: &std::path::Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    for file in fs::read_dir(&outbox).unwrap() {
        set(&file.unwrap().path(), if closed { 0o444 } else { 0o644 });
    }
    set(&outbox, if closed { 0o555 } else { 0o755 });
}

#[cfg(unix)] // file modes stand in for the sandbox
#[test]
fn a_member_that_cant_write_the_outbox_still_reports_and_its_hook_queues_it() {
    // Root writes past file modes, so the outbox can't be closed to it.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let lead_table = "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n";
    let laptop = Laptop::with_herd(json!({}), lead_table);
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let mut ledger = laptop.ledger();
    ledger["lead-alpha-laptop"] = laptop_lead(Value::Null);
    fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    let _broker = Broker::start(
        laptop.loopherd(),
        &laptop.config(),
        "lead-alpha-laptop",
        "alpha",
    );

    for (member, pane) in [("pr-7", "w1:p1"), ("lead-alpha-laptop", "w1:p-lead")] {
        let pane = [("HERDR_PANE_ID", pane)];
        let sandboxed = [pane[0], IN_SANDBOX];
        let before = laptop.outbox();
        close_outbox(&laptop, true);
        let reported = laptop.run_in(&sandboxed, &["report", "--kind", "note", "half done"], "");
        let handed_off = laptop.run_in(&sandboxed, &["handoff"], "step 3\n");
        let closed = laptop.outbox();
        close_outbox(&laptop, false);
        assert_eq!(succeeded(&reported), "", "{member}");
        assert_eq!(succeeded(&handed_off), "", "{member}");
        assert_eq!(closed, before, "{member}");

        // Claude Code runs hooks outside the sandbox.
        let stop = r#"{"session_id": "s1", "stop_hook_active": false}"#;
        succeeded(&laptop.run_in(&pane, &["stop-hook"], stop));

        let queued = laptop.outbox().split_off(before.len());
        let of_member = |line: &&Value| line["body"]["member"] == member;
        let own: Vec<&Value> = queued.iter().filter(of_member).collect();
        assert!(
            own.iter()
                .any(|line| line["body"]["entry"]["text"] == "half done"),
            "{member}: {queued:#?}"
        );
        assert!(
            own.iter()
                .any(|line| line["body"]["verb"] == "handoff_written"),
            "{member}: {queued:#?}"
        );
    }
}

#[cfg(unix)] // file modes close the outbox
#[test]
fn outside_a_sandbox_a_closed_outbox_still_warns() {
    // Root writes past file modes, so the outbox can't be closed to it.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let pane = [("HERDR_PANE_ID", "w1:p1")];
    let stop = r#"{"session_id": "s1", "stop_hook_active": false}"#;

    close_outbox(&laptop, true);
    let reported = laptop.run_in(&pane, &["report", "--kind", "note", "half done"], "");
    let handed_off = laptop.run_in(&pane, &["handoff"], "step 3\n");
    let stopped = laptop.run_in(&pane, &["stop-hook"], stop);
    close_outbox(&laptop, false);

    for out in [&reported, &handed_off, &stopped] {
        let err = succeeded(out);
        assert!(
            err.contains("warning: queue the writes for the authority: open "),
            "{err}"
        );
    }
}

#[cfg(unix)] // Windows refuses to open a directory as it refuses a write
#[test]
fn in_a_sandbox_an_outbox_that_fails_otherwise_still_warns() {
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let lock = laptop.state().join("authority/outbox/.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();

    let pane = [("HERDR_PANE_ID", "w1:p1"), IN_SANDBOX];
    let err = succeeded(&laptop.run_in(&pane, &["report", "--kind", "note", "half done"], ""));

    assert!(
        err.contains("warning: queue the writes for the authority: open "),
        "{err}"
    );
}

#[test]
fn tell_in_this_machines_lead_goes_to_its_broker_here() {
    let laptop = Laptop::new(json!({}));
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": laptop_lead(alive())});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();

    let pane = [("HERDR_PANE_ID", "w1:p-lead")];
    let out = laptop.run_in(&pane, &["tell", "pr-7", "rebase"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("no broker is running for lead-alpha-laptop, so it can't tell"),
        "{err}"
    );
}

#[test]
fn a_hook_without_a_pairing_stays_silent_and_a_report_says_why_it_fails() {
    let laptop = Laptop::new(json!({}));
    fs::remove_file(laptop.config().join("authority/client.json")).unwrap();
    let pane = [("HERDR_PANE_ID", "w1:p1")];

    let stop = r#"{"session_id": "s1", "stop_hook_active": false}"#;
    let out = laptop.run_in(&pane, &["stop-hook"], stop);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    let out = laptop.run(&["report", "--as", "pr-7", "--kind", "done", "merged"], "");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(
            "client.json; pair again with the `loopherd authority join` command \
             the host's `loopherd authority pair` prints"
        ),
        "{err}"
    );
}

/// More input than a pipe holds, so the write always outlives the hook.
#[test]
fn a_hook_that_exits_before_reading_its_stdin_still_gives_its_output() {
    let laptop = Laptop::new(json!({}));
    fs::remove_file(laptop.config().join("authority/client.json")).unwrap();

    let input = " ".repeat(1 << 20);
    let out = laptop.run_in(&[("HERDR_PANE_ID", "w1:p1")], &["stop-hook"], &input);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn loopherd_host_refuses_on_a_machine_joined_to_no_authority() {
    let laptop = Laptop::new(json!({}));
    fs::write(laptop.config().join("config.toml"), "host = \"laptop\"\n").unwrap();

    let out = laptop.run(&["host"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("`loopherd authority join <url>` joins one"),
        "{err}"
    );
    assert!(
        err.contains("`loopherd herd share <herd>` then publishes a herd"),
        "{err}"
    );
}

#[test]
fn loopherd_host_refuses_a_host_label_other_than_the_paired_device() {
    let laptop = Laptop::new(json!({}));
    let config = format!("authority = {URL:?}\nhost = \"tablet\"\n");
    fs::write(laptop.config().join("config.toml"), config).unwrap();

    let out = laptop.run(&["host"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("config.toml's host is tablet, but this machine is paired as laptop"),
        "{err}"
    );
}

#[test]
fn a_joined_machine_revives_its_own_worker_and_queues_its_writes() {
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let added = laptop.outbox().len();

    let out = laptop.run(&["revive", "--name", "pr-7"], "");
    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "OUT {said} ERR {err}");

    assert!(said.contains("resumed pr-7 w1:p1"), "{said}");
    let queued = laptop.outbox();
    assert_eq!(verbs(&queued[added..]), [("mailbox_append", "pr-7")]);
    assert_eq!(queued[added]["body"]["entry"]["resumed"], true);
}

/// This test process, as the ledger records a live lead's Claude.
fn alive() -> Value {
    let start: u64 = fakes::own_start().parse().unwrap();
    json!({"pid": std::process::id(), "start": start})
}

#[test]
fn a_lead_on_a_joined_machine_is_planned_here_named_for_this_host() {
    let laptop = Laptop::with_herd(
        json!({}),
        // prefer, so native Windows, which has no sandbox, still plans the lead
        "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n",
    );
    let repo = laptop.repo();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);

    let out = laptop.run(&["lead", "alpha", "--dry-run"], "");

    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}{err}");
    assert!(said.starts_with("name lead-alpha-laptop\n"), "{said}");
    assert!(laptop.outbox().is_empty());

    let out = laptop.run(&["lead", "alpha", "--host", "desktop.invalid"], "");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "loopherd lead: --host desktop.invalid: a lead starts on the machine that runs `lead`; \
         run it on desktop.invalid\n"
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_lead_started_on_a_joined_machine_queues_its_record_for_the_authority() {
    let laptop = Laptop::with_herd(
        json!({}),
        "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n",
    );
    laptop.make_repo_with_origin();

    let mut lead = laptop.loopherd();
    let out = brokers::leashed(&mut lead)
        .args(["lead", "alpha"])
        .output()
        .unwrap();

    succeeded(&out);
    let record = &laptop.ledger()["lead-alpha-laptop"];
    assert_eq!(record["role"], "lead", "{record}");
    assert_eq!(record["host"], "laptop", "{record}");
    let queued = laptop.outbox();
    assert!(
        verbs(&queued).contains(&("member_set", "lead-alpha-laptop")),
        "{queued:?}"
    );
    let set = queued
        .iter()
        .rfind(|line| line["body"]["verb"] == "member_set")
        .unwrap();
    assert_eq!(&set["body"]["record"], record);
}

#[test]
fn feed_in_this_machines_lead_goes_to_its_broker_here_and_a_persons_to_the_herds_host() {
    let laptop = Laptop::new(json!({}));
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": {
        "name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "session_id": null,
        "repo": "/", "worktree": null, "workspace": "w1", "prompt": "lead",
        "prompt_sent": true, "created": "2026-12-19T09:00:00Z", "role": "lead",
        "herd": "alpha", "host": "laptop", "socket": "/run/laptop/herdr.sock",
        "process": alive(),
    }});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();

    let out = laptop.run_in(&[("HERDR_PANE_ID", "w1:p-lead")], &["feed", "alpha"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("no broker is running for lead-alpha-laptop, so it can't feed"),
        "{err}"
    );

    let out = laptop.run(&["feed", "alpha"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(!err.contains("broker"), "{err}");
    assert!(err.contains("look up desktop.invalid:7443"), "{err}");
}

#[test]
fn gate_and_land_in_this_machines_lead_go_to_its_broker_here() {
    let laptop = Laptop::new(json!({}));
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": {
        "name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "session_id": null,
        "repo": "/", "worktree": null, "workspace": "w1", "prompt": "lead",
        "prompt_sent": true, "created": "2026-12-19T09:00:00Z", "role": "lead",
        "herd": "alpha", "host": "laptop", "socket": "/run/laptop/herdr.sock",
        "process": alive(),
    }});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let sha = "0123456789abcdef0123456789abcdef01234567";

    for args in [vec!["gate", sha], vec!["land", "12", sha]] {
        let out = laptop.run_in(&[("HERDR_PANE_ID", "w1:p-lead")], &args, "");

        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains("no broker is running for lead-alpha-laptop"),
            "{args:?}: {err}"
        );
    }
    assert!(laptop.outbox().is_empty());
}

#[test]
fn feed_in_this_machines_lead_fails_naming_a_config_toml_it_cant_read() {
    let laptop = Laptop::new(json!({}));
    let config = format!("authority = {URL:?}\nhost = \"laptop\"\n[max]\nalpha = 0\n");
    fs::write(laptop.config().join("config.toml"), config).unwrap();
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": {
        "name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "session_id": null,
        "repo": "/", "worktree": null, "workspace": "w1", "prompt": "lead",
        "prompt_sent": true, "created": "2026-12-19T09:00:00Z", "role": "lead",
        "herd": "alpha", "host": "laptop", "socket": "/run/laptop/herdr.sock",
        "process": alive(),
    }});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();

    let out = laptop.run_in(&[("HERDR_PANE_ID", "w1:p-lead")], &["feed", "alpha"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("feed can't tell where to reserve names") && err.contains("config.toml"),
        "{err}"
    );
    assert!(laptop.outbox().is_empty());
}

#[test]
fn feed_in_this_machines_lead_fails_naming_a_config_toml_broken_since_its_broker_started() {
    let laptop = Laptop::new(json!({}));
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": laptop_lead(Value::Null)});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let _broker = Broker::start(
        laptop.loopherd(),
        &laptop.config(),
        "lead-alpha-laptop",
        "alpha",
    );
    let config = format!("authority = {URL:?}\nhost = \"laptop\"\n[max]\nalpha = 0\n");
    fs::write(laptop.config().join("config.toml"), config).unwrap();

    let out = laptop.run_in(&[("HERDR_PANE_ID", "w1:p-lead")], &["feed", "alpha"], "");

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("feed can't tell where to reserve names") && err.contains("config.toml"),
        "{err}"
    );
}

fn laptop_lead(process: Value) -> Value {
    json!({
        "name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "session_id": null,
        "repo": "/", "worktree": null, "workspace": "w1", "prompt": "lead",
        "prompt_sent": true, "created": "2026-12-19T09:00:00Z", "role": "lead",
        "herd": "alpha", "host": "laptop", "socket": "/run/laptop/herdr.sock",
        "process": process,
    })
}

#[test]
fn a_joined_machine_runs_the_restart_of_a_lead_it_hosts_here() {
    let laptop = Laptop::new(json!({}));
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": laptop_lead(Value::Null)});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let handoffs = laptop.state().join("handoffs/lead-alpha-laptop");
    fs::create_dir_all(&handoffs).unwrap();
    fs::write(handoffs.join("handoff.md"), "step 3\n").unwrap();

    let out = laptop.run(&["restart", "lead-alpha-laptop"], "");

    // It reaches restart's own checks against this machine's herdr, whose fake has no agents.
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "loopherd restart: no live agent is named lead-alpha-laptop; run loopherd revive first\n"
    );
}

#[test]
fn a_joined_machine_runs_the_restart_of_its_own_worker_here() {
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let handoffs = laptop.state().join("handoffs/pr-7");
    fs::create_dir_all(&handoffs).unwrap();
    fs::write(handoffs.join("handoff.md"), "step 3\n").unwrap();

    let out = laptop.run(&["restart", "pr-7"], "");

    // It reaches restart's own checks against this machine's herdr, whose fake has no agents.
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "loopherd restart: no live agent is named pr-7; run loopherd revive first\n"
    );
    assert_eq!(out.status.code(), Some(1));
}

/// What a joined machine says to a `restart` only the herd's host runs.
fn restart_refusal() -> String {
    format!(
        "loopherd restart: `restart` runs on the herd's host; this machine is joined to {URL} \
         (D277)\n"
    )
}

#[test]
fn a_joined_machine_refuses_to_restart_a_desktop_member_or_itself_outside_its_own_lead() {
    let mut desktop = desktop_member("lead-alpha");
    desktop["lead-alpha"]["role"] = json!("lead");
    desktop["pr-1"] = desktop_member("pr-1")["pr-1"].take();
    let laptop = Laptop::new(desktop);
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let before = laptop.files();
    for written in ["ledger.json", "authority/outbox/alpha.jsonl"] {
        assert!(
            !before[&laptop.state().join(written)].is_empty(),
            "{written}"
        );
    }

    for args in [
        ["restart", "lead-alpha"],
        ["restart", "pr-1"],
        ["restart", "nobody"],
        ["restart", "--self"],
    ] {
        // The pane pr-7 has here and the desktop's members have there.
        let out = laptop.run_in(&[("HERDR_PANE_ID", "w1:p1")], &args, "");

        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            restart_refusal(),
            "{args:?}"
        );
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(
            laptop.changed_since(&before),
            Vec::<PathBuf>::new(),
            "{args:?}"
        );
    }
}

#[test]
fn a_joined_machine_refuses_its_shepherds_restart_of_itself_and_changes_nothing() {
    let laptop = Laptop::new(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    // All an armed restart needs: this test process recorded as the
    // shepherd's Claude, the prompt hook, and a handoff.
    let record = json!({
        "pane": "w1:p-shepherd", "socket": "/run/laptop/herdr.sock", "process": alive(),
        "session": "s-1", "at": "2026-12-19T09:00:00Z", "used": false,
    });
    fs::write(laptop.state().join("shepherd.json"), record.to_string()).unwrap();
    let claude_dir = laptop.root.path().join("claude").display().to_string();
    let settings = format!("{claude_dir}/settings.json");
    let claude = std::process::id().to_string();
    let in_shepherd = [
        ("HERDR_PANE_ID", "w1:p-shepherd"),
        ("CLAUDE_PID", &claude),
        ("CLAUDE_CONFIG_DIR", &claude_dir),
    ];
    let install = ["install-hook", "--settings", &settings];
    succeeded(&laptop.run_in(&in_shepherd, &install, ""));
    // It lands in the shepherd's handoffs only from a pane read as the shepherd's.
    succeeded(&laptop.run_in(&in_shepherd, &["handoff"], "## Next\n"));
    assert!(
        laptop
            .state()
            .join("handoffs/shepherd/handoff.md")
            .is_file()
    );
    let before = laptop.files();

    let out = laptop.run_in(&in_shepherd, &["restart", "--self"], "");

    assert_eq!(String::from_utf8_lossy(&out.stderr), restart_refusal());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(laptop.changed_since(&before), Vec::<PathBuf>::new());
}

/// Herdr with an idle `lead-alpha-laptop`, whose `/clear` records session `s2`
/// in `ledger`, as Claude's SessionStart hook would.
fn herdr_with_a_lead_that_clears(ledger: &std::path::Path) -> String {
    let ledger = fakes::sh_path(ledger);
    let agent = r#"{"name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "tab_id": "w1:t1", "workspace_id": "w1", "agent_status": "idle", "agent_session": {"value": "s1"}}"#;
    let cases = format!(
        r#"case "$1 $2" in
  "agent list") echo '{{"result": {{"agents": [{agent}]}}}}'; exit ;;
esac
case "$*" in
  "agent prompt lead-alpha-laptop /clear"*) sed -i 's/"s1"/"s2"/' "{ledger}" ;;
esac
"#
    );
    HERDR.replacen("case ", &format!("{cases}case "), 1)
}

#[test]
fn a_joined_machines_lead_restarts_itself_here_and_queues_its_writes() {
    let laptop = Laptop::with_herd(
        json!({}),
        "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n",
    );
    fakes::executable(
        &laptop.bin().join("herdr"),
        herdr_with_a_lead_that_clears(&laptop.state().join("ledger.json")),
    );
    fs::create_dir_all(laptop.state()).unwrap();
    let write_lead = |process| {
        let mut lead = laptop_lead(process);
        lead["session_id"] = json!("s1");
        let ledger = json!({"lead-alpha-laptop": lead});
        fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    };
    write_lead(Value::Null);
    let handoffs = laptop.state().join("handoffs/lead-alpha-laptop");
    fs::create_dir_all(&handoffs).unwrap();
    fs::write(handoffs.join("handoff.md"), "step 3\n").unwrap();
    let _broker = Broker::start(
        laptop.loopherd(),
        &laptop.config(),
        "lead-alpha-laptop",
        "alpha",
    );
    let in_lead = [("HERDR_PANE_ID", "w1:p-lead")];
    succeeded(&laptop.run_in(&in_lead, &["report", "--kind", "handoff", "at step 3"], ""));

    let out = laptop.run_in(&in_lead, &["restart", "--self"], "");

    succeeded(&out);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.starts_with("lead-alpha-laptop restarts in this pane once"),
        "{said}"
    );
    // A broker and its waiter refuse to start under their lead's Claude, so this
    // test process stands in for that Claude only once the waiter holds its claim.
    write_lead(alive());
    let claude = std::process::id().to_string();
    let in_claude = [in_lead[0], ("CLAUDE_PID", &claude)];
    let before_stop = laptop.outbox().len();
    let stop = json!({
        "session_id": "s1", "hook_event_name": "Stop", "stop_hook_active": false,
        "background_tasks": [], "session_crons": [],
    });
    succeeded(&laptop.run_in(&in_claude, &["stop-hook"], &stop.to_string()));

    let restarted = |line: &Value| line["body"]["record"]["session_id"] == "s2";
    let started = |line: &Value| line["body"]["entry"]["kind"] == "start";
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let queued = laptop.outbox().split_off(before_stop);
        if queued.iter().any(restarted) && queued.iter().any(started) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never queued the restart: {queued:#?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(laptop.ledger()["lead-alpha-laptop"]["session_id"], "s2");
    assert!(!handoffs.join("handoff.md").exists());
}

#[test]
fn a_joined_machine_reads_its_own_members_pane_and_refuses_a_desktop_members_naming_its_host() {
    let laptop = Laptop::new(desktop_member("pr-1"));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    let queued = laptop.outbox();
    let agents = r#"{"result": {"agents": [{"name": "pr-7", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "working", "agent_session": {"value": "s1"}}]}}"#;
    fakes::executable(
        &laptop.bin().join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2 $3\" in\n  \"agent list \") echo '{agents}' ;;\n  \
             \"agent read w1:p1\") echo 'running the tests' ;;\n  *) exit 1 ;;\nesac\n"
        ),
    );

    let own = laptop.run(&["read", "pr-7"], "");
    let desktops = laptop.run(&["read", "pr-1"], "");

    succeeded(&own);
    assert_eq!(String::from_utf8_lossy(&own.stdout), "running the tests\n");
    assert_eq!(laptop.outbox(), queued);
    assert_eq!(
        String::from_utf8_lossy(&desktops.stderr),
        "loopherd read: refused: pr-1 runs on desktop.invalid; run it there\n"
    );
    assert_eq!(desktops.status.code(), Some(1));
    assert!(desktops.stdout.is_empty());
}

/// A laptop joined to the desktop, with herd `mine` defined here too, private.
fn with_a_private_herd(desktop_members: Value) -> Laptop {
    let laptop = Laptop::new(desktop_members);
    laptop.define("mine", "");
    laptop
}

fn files_under(dir: PathBuf) -> Vec<PathBuf> {
    let (mut found, mut dirs) = (vec![], vec![dir]);
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => dirs.push(path),
                false => found.push(path),
            }
        }
    }
    found.sort();
    found
}

/// What a private herd's commands leave of the authority's files here. Reads
/// none: on Windows, reading a file another process holds can fail.
fn authority_files(laptop: &Laptop) -> Vec<PathBuf> {
    files_under(laptop.state().join("authority"))
}

/// The same laptop with no authority, holding herd `mine` alone.
fn embedded_with_the_herd() -> Laptop {
    let laptop = with_a_private_herd(json!({}));
    fs::remove_dir_all(laptop.config().join("authority")).unwrap();
    fs::remove_dir_all(laptop.state().join("authority")).unwrap();
    fs::write(laptop.config().join("config.toml"), "host = \"laptop\"\n").unwrap();
    laptop
}

/// Herdr with `member` working in pane `w1:p1`, whose screen reads `running the tests`.
fn herdr_showing(member: &str) -> String {
    let agent = format!(
        r#"{{"name": "{member}", "pane_id": "w1:p1", "tab_id": "w1:t1", "workspace_id": "w1", "agent_status": "working", "agent_session": {{"value": "s1"}}}}"#
    );
    let cases = format!(
        r#"case "$1 $2" in
  "agent list") echo '{{"result": {{"agents": [{agent}]}}}}'; exit ;;
  "agent read") echo 'running the tests'; exit ;;
esac
"#
    );
    HERDR.replacen("case ", &format!("{cases}case "), 1)
}

/// What `args` print and exit with on `laptop`, its own paths and the times cut out.
fn ran(laptop: &Laptop, args: &[&str]) -> (String, String, Option<i32>) {
    printed(laptop, &laptop.run(args, ""))
}

/// `text` with each `2026-12-27 00:36` in it as `TIME`.
fn without_minutes(text: &str) -> String {
    const SHAPE: &[u8] = b"0000-00-00 00:00";
    let is_minute = |found: &[u8]| {
        let mut pairs = found.iter().zip(SHAPE);
        pairs.all(|(byte, shape)| match shape {
            b'0' => byte.is_ascii_digit(),
            _ => byte == shape,
        })
    };
    let (mut cut, mut rest) = (String::new(), text);
    while let Some(at) = rest.as_bytes().windows(SHAPE.len()).position(is_minute) {
        cut += &rest[..at];
        cut += "TIME";
        rest = &rest[at + SHAPE.len()..];
    }
    cut + rest
}

/// What `out` holds, `laptop`'s own paths and the times cut out.
fn printed(laptop: &Laptop, out: &Output) -> (String, String, Option<i32>) {
    let root = laptop.root.path().display().to_string();
    let cut = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes).replace(&root, "ROOT");
        // Git spells a Windows path with forward slashes.
        let text = text.replace(&root.replace('\\', "/"), "ROOT");
        let text = without_minutes(&text);
        let words = text.split_inclusive(char::is_whitespace);
        let mut waited = false;
        let timeless = words.map(|word| match word {
            _ if std::mem::take(&mut waited) => "SECS ",
            word if word.contains("202") && word.contains(':') => "TIME ",
            word => {
                waited = word.starts_with("\"so_far_secs\"");
                word
            }
        });
        timeless.collect::<String>()
    };
    (cut(&out.stdout), cut(&out.stderr), out.status.code())
}

#[test]
fn two_machines_output_compares_equal_whichever_minute_each_command_ran_in() {
    let (one, other) = (embedded_with_the_herd(), embedded_with_the_herd());
    for (laptop, at) in [
        (&one, "2026-12-27T00:36:59Z"),
        (&other, "2026-12-27T00:37:00Z"),
    ] {
        succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
        let mailbox = laptop.state().join("reports/pr-7/mailbox.jsonl");
        let entry = json!({"at": at, "kind": "done", "text": "up at 00:36 on 2026-12-27"});
        fs::write(mailbox, format!("{entry}\n")).unwrap();
    }

    let reports = ["reports", "pr-7", "--all"];
    let (out, err, code) = ran(&one, &reports);
    assert_eq!(
        (out.as_str(), code),
        ("pr-7 done TIME UTC up at 00:36 on 2026-12-27\n", Some(0)),
        "{err}"
    );
    assert_eq!((out, err, code), ran(&other, &reports));
    // A table's time without its zone, and an RFC 3339 one.
    for args in [&["stats"][..], &["stats", "--json"]] {
        let (out, err, _) = ran(&one, args);
        assert!(out.contains("TIME "), "{args:?}: {out}{err}");
        assert!(!out.contains("202"), "{args:?}: {out}{err}");
    }
}

/// What `loopherd view` prints and exits with where it has no terminal. Given
/// one, even with its stdin and stdout piped, it opens there and stays.
fn view_without_a_terminal(laptop: &Laptop) -> (String, String, Option<i32>) {
    let mut command = laptop.loopherd();
    command.arg("view").stdin(Stdio::null());
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe; a new session has no controlling terminal.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x8;
        command.creation_flags(DETACHED_PROCESS);
    }
    printed(laptop, &command.output().unwrap())
}

#[test]
fn a_private_herds_commands_run_as_on_an_embedded_machine_with_the_authority_down() {
    let (joined, embedded) = (with_a_private_herd(json!({})), embedded_with_the_herd());
    let before = authority_files(&joined);
    let same = |args: &[&str]| {
        let (here, there) = (ran(&joined, args), ran(&embedded, args));
        assert_eq!(here, there, "{args:?}");
        here
    };
    let succeed = |args: &[&str]| {
        let (out, err, code) = same(args);
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
        out
    };
    let show = |member: &str| {
        for laptop in [&joined, &embedded] {
            fakes::executable(&laptop.bin().join("herdr"), herdr_showing(member));
        }
    };

    succeed(&["add", "mine", "pr", "7"]);
    succeed(&["report", "--as", "pr-7", "--kind", "done", "up"]);
    assert!(succeed(&["reports", "--herd", "mine", "--all"]).contains("up"));
    assert!(succeed(&["reports", "pr-7", "--all"]).contains("up"));
    succeed(&["stats", "--herd", "mine", "--json"]);
    succeed(&["revive", "--name", "pr-7"]);
    succeed(&["revive"]);
    show("pr-7");
    assert_eq!(succeed(&["read", "pr-7"]), "running the tests\n");
    same(&["tell", "pr-7", "hello"]);
    same(&["prompt", "pr-7"]);
    same(&["restart", "pr-7"]);
    let view = view_without_a_terminal(&joined);
    assert_eq!(view, view_without_a_terminal(&embedded));
    assert!(!view.1.contains("runs on the herd's host"), "{view:?}");
    for laptop in [&joined, &embedded] {
        fakes::executable(&laptop.bin().join("herdr"), HERDR);
    }
    succeed(&["pause", "mine", "--reason", "lunch"]);
    assert!(joined.state().join("paused/mine").exists());
    same(&["feed", "mine"]);
    succeed(&["resume", "mine"]);
    assert!(!joined.state().join("paused/mine").exists());
    same(&["lead", "mine", "--dry-run"]);
    assert_eq!(succeed(&["herd", "get", "mine", "workspace"]), "\"ws\"\n");
    succeed(&["herd", "set", "mine", "queue.source", "\"echo 8\""]);
    succeed(&["herd", "unset", "mine", "stalled_after"]);
    succeed(&["herd", "upgrade", "mine"]);
    same(&["watch", "mine", "--timeout", "1"]);
    succeed(&["retire", "pr-7"]);
    same(&["release", "pr-7"]);
    // Feed starts the task with no authority to reserve its name with.
    assert!(succeed(&["feed", "mine"]).contains("pr-8"));
    assert_eq!(joined.ledger()["pr-8"]["herd"], "mine");
    assert_eq!(
        joined.ledger()["pr-8"]["host"],
        embedded.ledger()["pr-8"]["host"]
    );
    succeed(&["retire", "pr-8"]);
    same(&["herd", "rename", "mine", "ours"]);
    same(&["herd", "remove", "ours"]);

    assert_eq!(authority_files(&joined), before);
}

#[test]
fn a_private_herds_lead_starts_and_its_worker_restarts_as_on_an_embedded_machine() {
    let joined = with_a_private_herd(json!({}));
    let embedded = embedded_with_the_herd();
    let before = authority_files(&joined);
    for laptop in [&joined, &embedded] {
        laptop.define(
            "mine",
            "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n",
        );
        laptop.make_repo_with_origin();
    }
    let same = |args: &[&str]| {
        let (here, there) = (ran(&joined, args), ran(&embedded, args));
        assert_eq!(here, there, "{args:?}");
        here
    };

    let lead = |laptop: &Laptop| {
        let mut command = laptop.loopherd();
        let command = brokers::leashed(&mut command).args(["lead", "mine"]);
        printed(laptop, &command.output().unwrap())
    };
    let (out, err, code) = lead(&joined);
    assert_eq!((out.clone(), err.clone(), code), lead(&embedded));
    assert_eq!(code, Some(0), "{out}{err}");
    let lead = &joined.ledger()["lead-mine"];
    assert_eq!(lead["herd"], "mine", "{lead}");
    assert_eq!(lead["host"], embedded.ledger()["lead-mine"]["host"]);

    same(&["add", "mine", "pr", "7"]);
    for laptop in [&joined, &embedded] {
        let handoffs = laptop.state().join("handoffs/pr-7");
        fs::create_dir_all(&handoffs).unwrap();
        fs::write(handoffs.join("handoff.md"), "step 3\n").unwrap();
    }
    let (_, err, _) = same(&["restart", "pr-7"]);
    assert!(!err.contains("runs on the herd's host"), "{err}");
    assert_eq!(authority_files(&joined), before);
}

/// A laptop with a member `name` of its private herd `mine` in its ledger,
/// labelled as one started while `config.toml` named this host is.
fn with_a_private_member(desktop_members: Value, name: &str) -> Laptop {
    let laptop = with_a_private_herd(desktop_members);
    let mut member = laptop_lead(Value::Null);
    for (key, value) in [
        ("name", json!(name)),
        ("role", Value::Null),
        ("herd", json!("mine")),
        ("session_id", json!("s-mine")),
        ("pane_id", json!("w1:p9")),
    ] {
        member[key] = value;
    }
    fs::create_dir_all(laptop.state()).unwrap();
    fs::write(
        laptop.state().join("ledger.json"),
        json!({name: member}).to_string(),
    )
    .unwrap();
    laptop
}

fn said(out: &Output) -> (String, String, Option<i32>) {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
    (text(&out.stdout), text(&out.stderr), out.status.code())
}

#[test]
fn a_private_members_reports_and_hooks_never_enter_the_outbox_beside_a_followed_herds() {
    let laptop = with_a_private_member(json!({}), "my-1");
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    assert!(!laptop.outbox().is_empty());

    let in_member = [("HERDR_PANE_ID", "w1:p9")];
    succeeded(&laptop.run_in(
        &in_member,
        &["report", "--kind", "done", "secret-words"],
        "",
    ));
    let stop = json!({
        "session_id": "s-mine", "hook_event_name": "Stop", "stop_hook_active": false,
        "background_tasks": [], "session_crons": [],
    });
    succeeded(&laptop.run_in(&in_member, &["stop-hook"], &stop.to_string()));
    succeeded(&laptop.run(&["report", "--as", "pr-7", "--kind", "done", "for-all"], ""));

    let (out, _, _) = said(&laptop.run(&["reports", "my-1", "--all"], ""));
    assert!(out.contains("secret-words"), "{out}");
    let shared = |path: &PathBuf| path.starts_with(laptop.state().join("authority"));
    let files = laptop.files().into_iter().filter(|(path, _)| shared(path));
    let mut outbox = String::new();
    for (path, bytes) in files {
        let text = String::from_utf8_lossy(&bytes).to_string();
        for private in ["secret-words", "my-1", "s-mine", "\"mine\""] {
            assert!(!text.contains(private), "{private} in {}", path.display());
        }
        assert!(!path.ends_with("mine.jsonl") && !path.ends_with("mine.queued"));
        outbox += &text;
    }
    assert!(outbox.contains("for-all"));
}

#[test]
fn a_member_in_both_a_private_and_a_followed_herd_is_refused_unless_its_herd_is_named() {
    let laptop = with_a_private_member(desktop_member("pr-1"), "pr-1");
    let herdr = herdr_showing("pr-1").replace("w1:p1", "w1:p9");
    let herdr = herdr.replace("\"s1\"", "\"s-mine\"");
    fakes::executable(&laptop.bin().join("herdr"), herdr);

    let commands: [&[&str]; 8] = [
        &["read"],
        &["tell"],
        &["prompt"],
        &["retire"],
        &["release"],
        &["restart"],
        &["reports"],
        &["revive", "--name"],
    ];
    for command in commands {
        let mut args = command.to_vec();
        args.push("pr-1");
        if command == ["tell"] {
            args.push("hi");
        }
        let (out, err, code) = said(&laptop.run(&args, ""));
        assert_eq!((out.as_str(), code), ("", Some(1)), "{args:?}: {err}");
        assert!(
            err.contains("both mine, ") && err.contains(" and alpha, "),
            "{args:?}: {err}"
        );
        assert!(err.contains("mine/pr-1 or alpha/pr-1"), "{args:?}: {err}");
    }

    let own = laptop.run(&["read", "mine/pr-1"], "");
    succeeded(&own);
    assert_eq!(said(&own).0, "running the tests\n");
    let (_, err, code) = said(&laptop.run(&["read", "alpha/pr-1"], ""));
    assert!(
        err.contains("pr-1 runs on desktop.invalid; run it there"),
        "{err}"
    );
    assert_eq!(code, Some(1));
    let (_, err, code) = said(&laptop.run(&["read", "gamma/pr-1"], ""));
    assert!(err.contains("herd gamma has no member pr-1 here"), "{err}");
    assert_eq!(code, Some(1));
}

/// A laptop with herds `mine`, private, and `zeta`, shared, which follows `alpha` from `desk`.
fn with_all_three_kinds() -> Laptop {
    let laptop = with_a_private_herd(desktop_member("pr-1"))
        .synced()
        .published_by("desk", false);
    laptop.share("zeta");
    laptop
}

/// [`with_all_three_kinds`], with herd `alpha`'s lead defined and `alpha`
/// published by `desk`, on an authority a machine serves when `self_hosted`.
fn sharing_and_following(self_hosted: bool) -> Laptop {
    let lead = "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n";
    let laptop = Laptop::with_herd(json!({}), lead).published_by("desk", self_hosted);
    laptop.share("zeta");
    laptop
}

#[test]
fn a_machine_that_shares_a_herd_adds_to_and_leads_one_it_follows() {
    let laptop = sharing_and_following(false);

    succeeded(&laptop.run(&["lead", "alpha", "--dry-run"], ""));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));

    assert_eq!(laptop.ledger()["pr-7"]["host"], "laptop");
    assert!(verbs(&laptop.outbox()).contains(&("member_set", "pr-7")));
}

#[test]
fn a_machine_that_shares_a_herd_still_runs_no_member_of_one_hosted_through_a_serve() {
    let laptop = sharing_and_following(true);

    for args in [&["add", "alpha", "pr", "7"][..], &["lead", "alpha"]] {
        let (out, err, code) = said(&laptop.run(args, ""));
        assert_eq!(code, Some(2), "{args:?}: {out}{err}");
        assert_eq!(err, "alpha is hosted on desk; its members run there\n");
    }
    assert!(laptop.outbox().is_empty());
}

#[test]
fn a_hook_in_a_private_a_shared_and_a_followed_member_finds_its_own_by_pane() {
    let laptop = with_all_three_kinds();
    let member = |name: &str, herd: &str, pane: &str| {
        let mut member = laptop_lead(Value::Null);
        for (key, value) in [
            ("name", json!(name)),
            ("role", Value::Null),
            ("herd", json!(herd)),
            ("session_id", json!(format!("s-{name}"))),
            ("pane_id", json!(pane)),
        ] {
            member[key] = value;
        }
        member
    };
    let members = [
        ("my-1", "mine", "w1:p7"),
        ("z-1", "zeta", "w1:p8"),
        ("pr-7", "alpha", "w1:p9"),
    ];
    let ledger: serde_json::Map<String, Value> = members
        .iter()
        .map(|(name, herd, pane)| (name.to_string(), member(name, herd, pane)))
        .collect();
    fs::create_dir_all(laptop.state()).unwrap();
    fs::write(
        laptop.state().join("ledger.json"),
        json!(ledger).to_string(),
    )
    .unwrap();

    for (name, _, pane) in members {
        let in_pane = [("HERDR_PANE_ID", pane)];
        let said = format!("from-{name}");
        succeeded(&laptop.run_in(&in_pane, &["report", "--kind", "done", &said], ""));
        // A turn that ended after another, unreported one.
        let stop = json!({
            "session_id": format!("s-{name}"), "hook_event_name": "Stop",
            "stop_hook_active": false, "background_tasks": [], "session_crons": [],
            "last_assistant_message": format!("ended-{name}"),
        });
        succeeded(&laptop.run_in(&in_pane, &["stop-hook"], &stop.to_string()));
    }

    for (name, _, _) in members {
        let files = laptop.mailbox(name);
        for (other, _, _) in members {
            let held = files.contains(&format!("from-{other}"));
            assert_eq!(held, other == name, "{other} in {name}'s: {files}");
            let ended = files.contains(&format!("ended-{other}"));
            assert!(!ended || other == name, "{other} in {name}'s: {files}");
        }
        assert!(files.lines().count() > 1, "the hook wrote nothing: {files}");
    }
    let queued = laptop.outbox();
    assert!(!queued.is_empty());
    assert!(
        verbs(&queued).iter().all(|(_, member)| *member == "pr-7"),
        "{queued:?}"
    );
    let outbox = files_under(laptop.state().join("authority/outbox"));
    let names: Vec<_> = outbox.iter().filter_map(|p| p.file_name()).collect();
    for herd in ["mine", "zeta"] {
        let of = |name: &&&std::ffi::OsStr| name.to_string_lossy().starts_with(herd);
        assert!(!names.iter().any(|name| of(&name)), "{names:?}");
    }
}

/// The lines of `out` that start a herd, none of them indented.
fn headers<'a>(out: &'a str, herds: &[&str]) -> Vec<&'a str> {
    let named = |line: &&str| herds.contains(&line.split("  ").next().unwrap_or_default());
    out.lines().filter(named).collect()
}

#[test]
fn herds_and_status_list_all_three_kinds_by_name_with_only_the_followed_one_stale() {
    let laptop = with_all_three_kinds();
    succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
    succeeded(&laptop.run(&["pause", "zeta"], ""));
    let names = ["alpha", "mine", "zeta"];
    let stale = "alpha  followed from desk  stale since 2026-12-19T10:00:00Z";

    // `.invalid` resolves nowhere, so the authority is down.
    let (out, err, code) = said(&laptop.run(&["herds"], ""));
    let shown = headers(&out, &names);
    assert_eq!(shown.len(), 3, "{out}{err}");
    assert!(shown[0].starts_with(&format!("{stale}  repo ")), "{out}");
    assert!(shown[1].starts_with("mine  private  repo "), "{out}");
    assert!(shown[2].starts_with("zeta  shared  repo "), "{out}");
    assert!(err.contains("look up desktop.invalid"), "{err}");
    assert_eq!(code, Some(1), "{err}");

    let (out, err, code) = said(&laptop.run(&["status"], ""));
    let shown = headers(&out, &names);
    assert_eq!(shown.len(), 3, "{out}{err}");
    assert_eq!(shown[0], stale);
    assert_eq!(shown[1], "mine  private");
    assert!(shown[2].starts_with("zeta  shared  paused "), "{out}");
    assert!(out.contains("  pr-1 ") && out.contains("  pr-7 "), "{out}");
    assert_eq!(out.matches("shepherds\n").count(), 1, "{out}");
    assert!(out.contains("  3 herds"), "{out}");
    assert!(err.contains("look up desktop.invalid"), "{err}");
    assert_eq!(code, Some(1), "{err}");

    let out = laptop.run(&["status", "--json"], "");
    assert_eq!(out.status.code(), Some(1));
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    let herds = status["herds"].as_array().unwrap();
    let of = |key: &str| -> Vec<&Value> { herds.iter().map(|h| &h[key]).collect() };
    assert_eq!(of("name"), ["alpha", "mine", "zeta"]);
    assert_eq!(of("sharing"), ["followed", "private", "shared"]);
    assert_eq!(of("authority"), [&json!(URL), &Value::Null, &json!(URL)]);
    assert_eq!(herds[0]["followed_from"], "desk");
    assert_eq!(herds[0]["stale_since"], "2026-12-19T10:00:00Z");
    assert!(herds[1].get("stale_since").is_none() && herds[2].get("stale_since").is_none());
    let shepherds = status["shepherds"].as_array().unwrap();
    assert_eq!(shepherds.len(), 1, "{status}");
    assert_eq!(shepherds[0]["herds"], json!(names));
}

#[test]
fn a_machine_following_no_herd_shows_its_own_and_exits_0_with_the_authority_down() {
    let laptop = with_all_three_kinds();
    let config = laptop.config().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    // Following every herd, of which the last sync found none.
    fs::remove_dir_all(laptop.state().join("authority/cursors")).unwrap();
    for follow in ["", "follow = []\n"] {
        fs::write(&config, format!("{follow}{text}")).unwrap();
        succeeded(&laptop.run(&["pause", "--all"], ""));

        let (out, err, code) = said(&laptop.run(&["status"], ""));

        assert_eq!(headers(&out, &["mine", "zeta"]).len(), 2, "{out}{err}");
        assert_eq!(code, Some(0), "{follow}: {err}");
        let (out, err, code) = said(&laptop.run(&["herds"], ""));
        assert_eq!(headers(&out, &["mine", "zeta"]).len(), 2, "{out}{err}");
        assert_eq!(code, Some(0), "{follow}: {err}");
    }

    // With no herd to show at all, an authority that is down fails both.
    fs::write(&config, text.split("[shared]").next().unwrap()).unwrap();
    fs::remove_dir_all(laptop.config().join("herds")).unwrap();
    for command in ["herds", "status"] {
        let (out, err, code) = said(&laptop.run(&[command], ""));
        assert_eq!(code, Some(1), "{command}: {out}{err}");
    }
}

#[test]
fn herds_warns_that_a_private_herds_keeper_counts_for_nothing() {
    let laptop = with_all_three_kinds();
    for herd in ["mine", "zeta"] {
        let file = laptop.config().join(format!("herds/{herd}.toml"));
        let text = fs::read_to_string(&file).unwrap();
        fs::write(file, format!("keeper = \"bob\"\n{text}")).unwrap();
    }

    let (out, _, _) = said(&laptop.run(&["herds"], ""));

    let (own, shared) = out.split_once("zeta  shared").unwrap();
    let private = "warning: keeper bob counts only once the herd is shared; it is private, so \
                   this machine's shepherd acts on it";
    assert!(own.contains(private), "{out}");
    assert!(
        shared.contains("warning: keeper bob is no one on this authority"),
        "{out}"
    );
}

#[test]
fn pause_and_resume_all_act_on_private_and_shared_herds_and_name_the_followed_ones() {
    let laptop = with_all_three_kinds();
    let paused = || {
        let (out, _, _) = said(&laptop.run(&["status", "--json"], ""));
        let status: Value = serde_json::from_str(&out).unwrap();
        let herds = status["herds"].as_array().unwrap().clone();
        let paused = herds.iter().filter(|herd| !herd["paused"].is_null());
        let names = paused.map(|herd| herd["name"].as_str().unwrap().to_string());
        names.collect::<Vec<_>>()
    };
    let left = "left alone, as other machines publish them: alpha";

    let err = succeeded(&laptop.run(&["pause", "--all"], ""));
    assert!(err.contains(left), "{err}");
    assert_eq!(paused(), ["mine", "zeta"]);
    let err = succeeded(&laptop.run(&["resume", "--all"], ""));
    assert!(err.contains(left), "{err}");
    assert!(paused().is_empty());
    assert!(laptop.outbox().is_empty());
}

#[test]
fn a_followed_herds_shepherd_is_its_files_unless_config_toml_names_another() {
    let laptop = with_all_three_kinds();
    let shepherds = || {
        let (out, _, _) = said(&laptop.run(&["status", "--json"], ""));
        let status: Value = serde_json::from_str(&out).unwrap();
        let of = |s: &Value| (s["name"].as_str().unwrap().to_string(), s["herds"].clone());
        let shepherds = status["shepherds"].as_array().unwrap().iter().map(of);
        shepherds.collect::<BTreeMap<_, _>>()
    };
    assert_eq!(shepherds()["shepherd"], json!(["alpha", "mine", "zeta"]));

    let config = laptop.config().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{text}[shepherds]\nalpha = \"ann\"\nmine = \"ann\"\n"),
    )
    .unwrap();
    let split = shepherds();
    assert_eq!(split["shepherd"], json!(["mine", "zeta"]));
    assert_eq!(split["shepherd-ann"], json!(["alpha"]));
    let (out, _, _) = said(&laptop.run(&["herds"], ""));
    assert!(out.contains("  shepherd shepherd-ann\n"), "{out}");

    let (out, _, _) = said(&laptop.run(&["doctor"], ""));
    assert!(
        out.contains("[shepherds] mine in config.toml does nothing"),
        "{out}"
    );
    assert!(!out.contains("[shepherds] alpha"), "{out}");
    let fix = "loopherd herd set mine shepherd <name>";
    assert!(out.contains(fix), "{out}");
    let fix = fix.replace("<name>", "ann");
    let args: Vec<&str> = fix.split(' ').skip(1).collect();
    succeeded(&laptop.run(&args, ""));
}

#[cfg(unix)] // as for the reports of all three kinds below
#[test]
fn a_private_and_a_followed_member_of_one_name_are_told_apart_in_status_and_reports() {
    let mut theirs = desktop_member("pr-1");
    theirs["pr-1"]["started_by"] = json!({"person": "p1", "name": "bob"});
    theirs["pr-1"]["host"] = json!("desk");
    let laptop = with_a_private_member(theirs, "pr-1")
        .synced()
        .published_by("desk", false);

    let (out, err, _) = said(&laptop.run(&["status", "--json"], ""));
    let status: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {err}"));
    let host = |herd: &str| {
        let mut herds = status["herds"].as_array().unwrap().iter();
        let found = herds.find(|h| h["name"] == herd);
        found.unwrap_or_else(|| panic!("no {herd}: {out}"))["members"][0]["host"].clone()
    };
    assert_eq!(host("alpha"), "desk", "{out}");
    assert_eq!(host("mine"), Value::Null, "{out}");

    let key: [u8; 32] = Sha256::digest(URL).into();
    let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
    let copied = laptop.state().join("authority/mailboxes").join(prefix);
    for (dir, text) in [
        (laptop.state().join("reports"), "mine-asks"),
        (copied, "theirs-asks"),
    ] {
        let file = dir.join("pr-1/mailbox.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let entry = json!({"at": "2026-12-20T01:00:00Z", "kind": "question", "text": text});
        fs::write(file, format!("{entry}\n")).unwrap();
    }
    hide_token(&laptop);
    let (out, err, _) = said(&laptop.run(&["reports", "--all"], ""));
    let line = |text: &str| {
        let at = out
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {out}{err}"));
        let before = &out[..at];
        let start = before.rfind("pr-1").unwrap();
        let start = out[..start].rfind('\n').map_or(0, |n| n + 1);
        out[start..at].to_string()
    };
    assert!(line("mine-asks").starts_with("mine/pr-1 question"), "{out}");
    assert!(
        line("theirs-asks").starts_with("alpha/pr-1 (by bob) question"),
        "{out}"
    );
}

#[cfg(unix)] // no sandbox hides the token on Windows, so nothing reads the last sync
#[test]
fn reports_merge_all_three_kinds_questions_first_and_by_time() {
    let laptop = with_all_three_kinds();
    succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
    succeeded(&laptop.run(&["add", "zeta", "pr", "8"], ""));
    let key: [u8; 32] = Sha256::digest(URL).into();
    let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
    let copied = laptop.state().join("authority/mailboxes").join(prefix);
    let mailbox = |member: &str, hour: u8, kind: &str, text: &str| {
        let own = PathBuf::from(member).join("mailbox.jsonl");
        let own = laptop.files().into_keys().find(|path| path.ends_with(&own));
        let file = own.unwrap_or_else(|| copied.join(member).join("mailbox.jsonl"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let entry = json!({"at": format!("2026-12-20T0{hour}:00:00Z"), "kind": kind, "text": text});
        fs::write(file, format!("{entry}\n")).unwrap();
    };
    mailbox("pr-7", 3, "question", "third");
    mailbox("pr-8", 1, "done", "first");
    mailbox("pr-1", 2, "done", "second");
    hide_token(&laptop);
    let order = |args: &[&str]| {
        let (out, err, code) = said(&laptop.run(args, ""));
        assert_eq!(code, Some(0), "{err}");
        let words = out.split(|c: char| !c.is_alphanumeric()).map(String::from);
        let texts = words.filter(|w| ["first", "second", "third"].contains(&w.as_str()));
        texts.collect::<Vec<_>>()
    };

    assert_eq!(order(&["reports", "--all"]), ["first", "second", "third"]);
    assert_eq!(
        order(&["reports", "--all", "--tail", "2"]),
        ["second", "third"]
    );
    assert_eq!(order(&["reports"]), ["third", "first", "second"]);
}

#[test]
fn a_machine_with_no_authority_tags_no_herd() {
    let laptop = embedded_with_the_herd();
    succeeded(&laptop.run(&["pause", "mine"], ""));

    let (out, _, _) = said(&laptop.run(&["herds"], ""));
    assert!(out.contains("mine  repo "), "{out}");
    let (out, _, _) = said(&laptop.run(&["status"], ""));
    assert!(out.contains("mine  paused "), "{out}");
    let (out, _, _) = said(&laptop.run(&["status", "--json"], ""));
    let status: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(status["herds"][0]["name"], "mine");
    assert!(status["herds"][0].get("sharing").is_none(), "{status}");
    assert!(status["herds"][0].get("authority").is_none(), "{status}");
}

#[cfg(unix)] // no sandbox hides the token on Windows, so nothing reads the last sync
#[test]
fn stats_that_name_no_herd_show_this_machines_own_then_the_followed_ones() {
    let both = with_a_private_herd(desktop_member("pr-1")).synced();
    let (own, followed) = (
        embedded_with_the_herd(),
        Laptop::new(desktop_member("pr-1")).synced(),
    );
    for laptop in [&both, &followed] {
        hide_token(laptop);
    }
    for laptop in [&both, &own] {
        succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
        succeeded(&laptop.run(&["report", "--as", "pr-7", "--kind", "done", "up"], ""));
    }

    let (all, _, code) = ran(&both, &["stats"]);
    let (mine, _, own_code) = ran(&own, &["stats"]);
    let (theirs, err, their_code) = ran(&followed, &["stats"]);
    assert!(!mine.is_empty() && !theirs.is_empty(), "{err}");
    assert_eq!(all, mine + &theirs);
    assert_eq!(code, own_code.max(their_code));
}

#[test]
fn a_watch_wakes_on_this_machines_own_herds_with_the_authority_down() {
    let (joined, embedded) = (
        with_a_private_herd(desktop_member("pr-1")),
        embedded_with_the_herd(),
    );
    for laptop in [&joined, &embedded] {
        succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
        succeeded(&laptop.run(&["report", "--as", "pr-7", "--kind", "done", "up"], ""));
        let settings = laptop.root.path().join(".claude/settings.json");
        let settings = settings.to_str().unwrap();
        succeeded(&laptop.run(&["install-hook", "--settings", settings], ""));
    }
    let args = ["watch", "--timeout", "2"];
    let (out, _, code) = ran(&joined, &args);
    let (own, _, own_code) = ran(&embedded, &args);
    assert_eq!((&out, code), (&own, own_code));
    assert!(out.contains("pr-7"), "{out}");

    let naming_both = ["watch", "mine", "alpha", "--timeout", "3"];
    let (out, err, code) = said(&joined.run(&naming_both, ""));
    assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");
    let unwatched = "the followed herds go unwatched until the authority answers: ";
    assert_eq!(err.matches(unwatched).count(), 1, "{err}");
}

#[cfg(unix)] // no sandbox hides the token on Windows, so nothing reads the last sync
#[test]
fn follow_says_which_of_the_authoritys_herds_this_machine_follows() {
    let laptop = with_a_private_herd(desktop_member("pr-1")).synced();
    hide_token(&laptop);
    let config = laptop.config().join("config.toml");
    let joined = fs::read_to_string(&config).unwrap();

    for (follow, followed) in [
        ("", true),
        ("follow = [\"alpha\"]\n", true),
        ("follow = [\"beta\"]\n", false),
        ("follow = []\n", false),
    ] {
        fs::write(&config, format!("{follow}{joined}")).unwrap();
        for args in [&["herds"][..], &["status", "--json"]] {
            let (out, err, _) = ran(&laptop, args);
            assert!(out.contains("mine"), "{follow} {args:?}: {out}{err}");
            assert_eq!(out.contains("alpha"), followed, "{follow} {args:?}: {out}");
        }
        let (_, err, code) = ran(&laptop, &["lead", "alpha", "--dry-run"]);
        assert_eq!(code, Some(1));
        assert_eq!(
            err.contains("alpha has no [lead]"),
            followed,
            "{follow}: {err}"
        );
        let (out, err, _) = ran(&laptop, &["pause", "--all"]);
        assert!(!out.contains("alpha"), "{follow}: {out}");
        assert_eq!(err.contains("alpha"), followed, "{follow}: {err}");
        assert!(
            laptop.state().join("paused/mine").exists(),
            "{follow}: {err}"
        );
        assert!(!laptop.state().join("paused/alpha").exists());
        ran(&laptop, &["resume", "--all"]);
        assert!(!laptop.state().join("paused/mine").exists(), "{follow}");
    }
}

#[test]
fn init_and_rename_refuse_a_followed_herds_name() {
    let laptop = with_a_private_herd(json!({}));
    laptop.make_repo_with_origin();
    let repo = laptop.repo();
    let init = |herd: &str| {
        let mut command = laptop.loopherd();
        command.args([
            "init",
            "--herd",
            herd,
            "--tracker",
            "local",
            "--check",
            "true",
        ]);
        command.current_dir(&repo).stdin(Stdio::null());
        said(&command.output().unwrap())
    };

    let (_, err, code) = init("alpha");
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains(&format!("this machine follows a herd alpha on {URL}")),
        "{err}"
    );
    assert!(!laptop.config().join("herds/alpha.toml").exists());

    let (_, err, code) = said(&laptop.run(&["herd", "rename", "mine", "alpha"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains(&format!("this machine follows a herd alpha on {URL}")),
        "{err}"
    );
    assert!(laptop.config().join("herds/mine.toml").exists());

    // One repo's second herd takes more than a name.
    succeeded(&laptop.run(&["herd", "remove", "mine"], ""));
    let (out, err, code) = init("fresh");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(laptop.config().join("herds/fresh.toml").exists());
}

#[test]
fn a_herd_file_made_after_the_herd_it_shares_a_name_with_was_followed_is_left_unused() {
    let laptop = Laptop::new(desktop_member("pr-1")).synced();
    laptop.define("alpha", "");

    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    assert_eq!(laptop.ledger()["pr-7"]["host"], "laptop");
    assert!(!laptop.outbox().is_empty());
    let (out, _, code) = said(&laptop.run(&["doctor", "--json"], ""));
    let checks: Value = serde_json::from_str(&out).unwrap();
    let all = checks["checks"].as_array().unwrap();
    let clash = all.iter().find(|c| c["name"] == "herd alpha clash");
    let clash = clash.unwrap_or_else(|| panic!("no clash in {out}"));
    assert_eq!(clash["status"], "failure");
    let detail = clash["detail"].as_str().unwrap();
    let file = laptop.config().join("herds").join("alpha.toml");
    assert!(detail.contains(URL), "{detail}");
    assert!(detail.contains(&file.display().to_string()), "{detail}");
    assert!(detail.contains("the followed one is used"), "{detail}");
    assert_eq!(code, Some(1));
}

#[test]
fn a_name_a_private_herds_member_had_isnt_given_to_a_followed_herds_or_the_other_way_round() {
    let laptop = with_a_private_herd(json!({}));
    succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
    succeeded(&laptop.run(
        &["report", "--as", "pr-7", "--kind", "done", "secret-words"],
        "",
    ));
    succeeded(&laptop.run(&["add", "alpha", "pr", "8"], ""));
    for member in ["pr-7", "pr-8"] {
        succeeded(&laptop.run(&["retire", member], ""));
        succeeded(&laptop.run(&["release", member], ""));
    }
    let (ledger, outbox) = (laptop.ledger(), laptop.outbox());

    for (herd, number, was) in [("alpha", "7", "mine"), ("mine", "8", "alpha")] {
        let (_, err, code) = said(&laptop.run(&["add", herd, "pr", number], ""));
        assert_eq!(code, Some(1), "{herd}: {err}");
        assert!(
            err.contains(&format!("pr-{number} was herd {was}'s")),
            "{err}"
        );
    }
    assert_eq!(laptop.ledger(), ledger);
    assert_eq!(laptop.outbox(), outbox);
    assert!(!format!("{outbox:?}").contains("secret-words"));
}

#[test]
fn a_member_named_with_a_herd_it_isnt_in_is_refused() {
    let laptop = with_a_private_member(desktop_member("pr-1"), "pr-1");
    for name in ["alpha/pr-9", "mine/pr-9"] {
        let (_, err, code) = said(&laptop.run(&["retire", name], ""));
        assert_eq!(code, Some(1), "{name}: {err}");
        assert!(err.contains("has no member pr-9"), "{name}: {err}");
    }
    // In a private herd's lead's pane too, where a bare name is its herd's.
    let mut ledger = laptop.ledger();
    ledger["lead-mine"] = laptop_lead(Value::Null);
    ledger["lead-mine"]["name"] = json!("lead-mine");
    ledger["lead-mine"]["herd"] = json!("mine");
    fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    let in_lead = [("HERDR_PANE_ID", "w1:p-lead")];
    let (_, err, code) = said(&laptop.run_in(&in_lead, &["retire", "alpha/pr-1"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("alpha isn't this lead's herd"), "{err}");
    assert_ne!(laptop.ledger()["pr-1"]["retired"], true);
}

#[test]
fn a_herd_named_after_one_this_machine_stopped_following_stays_private() {
    let laptop = with_a_private_herd(desktop_member("pr-1"));
    let config = laptop.config().join("config.toml");
    let joined = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("follow = []\n{joined}")).unwrap();
    succeeded(&laptop.run(&["herd", "rename", "mine", "alpha"], ""));
    fs::write(&config, &joined).unwrap();

    succeeded(&laptop.run(&["pause", "alpha"], ""));

    assert!(laptop.state().join("paused/alpha").exists());
}

#[test]
fn a_followed_herds_lead_cant_pause_or_revive_this_machines_own_herds() {
    let laptop = with_a_private_herd(json!({}));
    fs::create_dir_all(laptop.state()).unwrap();
    let lead = json!({"lead-alpha-laptop": laptop_lead(Value::Null)});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let in_lead = [("HERDR_PANE_ID", "w1:p-lead")];

    for args in [&["revive"][..], &["pause", "--all"], &["pause", "mine"]] {
        let (_, err, code) = said(&laptop.run_in(&in_lead, args, ""));
        assert_eq!(code, Some(1), "{args:?}: {err}");
        assert!(
            err.contains("refused: this is lead lead-alpha-laptop's pane"),
            "{err}"
        );
    }
    assert!(!laptop.state().join("paused/mine").exists());
}

#[test]
fn a_private_members_hooks_work_while_a_followed_herds_copy_cant_be_read() {
    let laptop = with_a_private_member(json!({"pr-1": {"name": 7}}), "my-1");
    let stop = json!({
        "session_id": "s-mine", "hook_event_name": "Stop", "stop_hook_active": false,
        "background_tasks": [], "session_crons": [],
    });
    let in_member = [("HERDR_PANE_ID", "w1:p9")];
    succeeded(&laptop.run_in(&in_member, &["stop-hook"], &stop.to_string()));

    let mailbox = laptop.state().join("reports/my-1/mailbox.jsonl");
    assert!(fs::read_to_string(mailbox).unwrap().contains("stop"));
}

#[test]
fn stats_as_json_shows_this_machines_own_herds_with_the_authority_down() {
    let laptop = with_a_private_herd(json!({}));
    succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));

    let (out, err, code) = said(&laptop.run(&["stats", "--json"], ""));

    let stats: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    assert_eq!(stats["herds"][0]["herd"], "mine");
    assert!(err.contains("desktop.invalid"), "{err}");
    assert_eq!(code, Some(1));
}

#[test]
fn a_shepherd_claim_splits_off_a_private_herd_but_not_a_followed_one() {
    let laptop = with_a_private_herd(json!({}));
    let refusal = "writes herd files, which stay on the herd's host";
    let claim = |herd: &str| said(&laptop.run(&["shepherd", "claim", "--split", herd], "")).1;
    assert!(claim("alpha").contains(refusal));
    let err = claim("mine");
    assert!(!err.contains(refusal), "{err}");
}

#[test]
fn a_queues_name_a_followed_herds_member_had_is_skipped_and_the_next_one_starts() {
    let laptop = with_a_private_herd(json!({}));
    succeeded(&laptop.run(&["add", "alpha", "pr", "8"], ""));
    succeeded(&laptop.run(&["retire", "pr-8"], ""));
    succeeded(&laptop.run(&["release", "pr-8"], ""));
    let source = "\"echo 8; echo 9\"";
    succeeded(&laptop.run(&["herd", "set", "mine", "queue.source", source], ""));
    let skipped = "skipped: pr-8 was herd alpha's on this machine, and a private and a followed \
                   herd can't share a member's record and reports; pick another name\n";

    let (_, err, code) = said(&laptop.run(&["add", "mine", "pr", "8", "--dry-run"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("pr-8 was herd alpha's"), "{err}");
    let (out, err, code) = said(&laptop.run(&["feed", "mine", "--dry-run"], ""));
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains(skipped), "{out}");
    assert!(out.contains("would add pr-9 "), "{out}");
    assert!(!out.contains("would add pr-8"), "{out}");

    let (out, err, code) = said(&laptop.run(&["feed", "mine"], ""));
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains(skipped), "{out}");
    assert!(out.contains("added pr-9\n"), "{out}");
    assert_eq!(laptop.ledger()["pr-9"]["herd"], "mine");
    assert_eq!(laptop.ledger()["pr-8"]["herd"], "alpha");
}

/// Needs util-linux `script`, for a terminal to draw on.
#[cfg(target_os = "linux")]
#[test]
fn view_shows_followed_herds_beside_this_machines_own_and_with_none() {
    // The words a view of `laptop`'s draws in 6s, whatever moves the cursor between them.
    let drawn = |laptop: &Laptop| {
        let view = format!(
            "stty rows 50 cols 160; exec timeout 6 '{}' view",
            env!("CARGO_BIN_EXE_loopherd")
        );
        let mut command = laptop.loopherd();
        let path = command.get_envs().find(|(key, _)| *key == "PATH");
        let path = path.unwrap().1.unwrap().to_owned();
        let envs: Vec<_> = (command.get_envs())
            .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
            .collect();
        command = Command::new("script");
        let out = command
            .args(["-qec", &view, "/dev/null"])
            .env_clear()
            .envs(envs)
            .env("PATH", path)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut words = String::new();
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        while let Some(at) = text.find("\x1b[") {
            words += &text[..at];
            words.push(' ');
            let rest = &text[at + 2..];
            let end = rest
                .find(|c: char| c.is_ascii_alphabetic())
                .unwrap_or(rest.len() - 1);
            text = rest[end + 1..].to_string();
        }
        words + &text
    };
    let has = |shown: &str, words: &[&str]| {
        let shown: Vec<&str> = shown.split_whitespace().collect();
        for word in words {
            assert!(shown.contains(word), "{word}: {shown:?}");
        }
    };
    let laptop = with_all_three_kinds();
    succeeded(&laptop.run(&["add", "mine", "pr", "7"], ""));
    has(
        &drawn(&laptop),
        &["mine", "pr-7", "alpha", "followed", "desk", "stale", "pr-1"],
    );

    let follower = Laptop::new(desktop_member("pr-1"))
        .synced()
        .published_by("desk", false);
    has(
        &drawn(&follower),
        &["alpha", "followed", "desk", "stale", "pr-1"],
    );
}

/// `laptop`'s `config.toml`.
fn config_text(laptop: &Laptop) -> String {
    fs::read_to_string(laptop.config().join("config.toml")).unwrap()
}

/// Drops what waits in herd `alpha`'s outbox, as once `loopherd host` sent it all.
fn sent(laptop: &Laptop) {
    fs::write(laptop.state().join("authority/outbox/alpha.jsonl"), "").unwrap();
}

#[test]
fn unfollow_refuses_while_members_of_the_herd_run_here_or_their_writes_wait() {
    let laptop = with_a_private_herd(json!({})).synced();
    succeeded(&laptop.run(&["add", "mine", "pr", "1"], ""));
    succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
    succeeded(&laptop.run(&["add", "alpha", "pr", "8"], ""));
    let before = config_text(&laptop);

    let (_, err, code) = said(&laptop.run(&["authority", "unfollow", "alpha"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("runs members of alpha: pr-7, pr-8;"), "{err}");

    succeeded(&laptop.run(&["retire", "pr-7"], ""));
    succeeded(&laptop.run(&["retire", "pr-8"], ""));
    let (_, err, code) = said(&laptop.run(&["authority", "unfollow", "alpha"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("once `loopherd host` has sent it"), "{err}");
    assert_eq!(config_text(&laptop), before);

    // All sent but the last, and none answered.
    let queued = laptop.outbox();
    let sent_through = |count: usize| {
        let awaiting: BTreeMap<String, Value> = (queued[..count].iter().enumerate())
            .map(|(line, queued)| {
                let awaited = json!({
                    "write_id": queued["write_id"], "verb": queued["body"]["verb"], "line": line,
                });
                ((line + 1).to_string(), awaited)
            })
            .collect();
        let cursor = json!({
            "lines": count, "last": queued[count - 1]["write_id"], "awaiting": awaiting,
        });
        let path = laptop.state().join("authority/outbox/alpha.sent");
        fs::write(path, cursor.to_string()).unwrap();
    };
    sent_through(queued.len() - 1);
    let (_, err, code) = said(&laptop.run(&["authority", "unfollow", "alpha"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("once `loopherd host` has sent it"), "{err}");

    sent_through(queued.len());
    // `.invalid` resolves nowhere, so it goes by the herds last synced.
    let (out, err, code) = said(&laptop.run(&["authority", "unfollow", "alpha"], ""));
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("this machine follows no herd"), "{out}");
    let unanswered = format!("hasn't answered {} writes", queued.len());
    assert!(out.contains(&unanswered), "{out}");
    assert!(config_text(&laptop).contains("follow = []\n"));
    assert_eq!(laptop.ledger()["pr-1"]["retired"], false);
}

/// Runs `args` on `laptop` with its herdr holding the agent's start until
/// `meanwhile` is done, and returns what both said.
#[cfg(unix)]
fn while_starting(laptop: &Laptop, args: &[&str], meanwhile: impl Fn() -> Output) -> [Output; 2] {
    let (reached, go) = (
        laptop.root.path().join("reached"),
        laptop.root.path().join("go"),
    );
    let held = format!(
        "\"agent start\") : > '{}'; n=0; while [ ! -e '{}' ] && [ $n -lt 1200 ]; do sleep 0.05; \
         n=$((n + 1)); done; echo",
        reached.display(),
        go.display()
    );
    let herdr = HERDR.replacen("\"agent start\") echo", &held, 1);
    fakes::executable(&laptop.bin().join("herdr"), &herdr);
    let mut command = laptop.loopherd();
    let start = brokers::leashed(&mut command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !reached.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let reached = reached.exists();
    let met = meanwhile();
    fs::write(go, "").unwrap();
    let started = start.wait_with_output().unwrap();
    assert!(reached, "{args:?} started no agent: {started:?}");
    [started, met]
}

#[cfg(unix)]
#[test]
fn unfollow_refuses_while_a_lead_or_a_member_of_the_herd_is_starting() {
    let rest = "[lead]\nprompt = \"lead {herd}\"\nsandbox = \"prefer\"\n\
                [template.groom]\nparams = []\nslot = false\nprompt = \"groom\"\n";
    for (args, name) in [
        (&["lead", "alpha"][..], "lead-alpha-laptop"),
        // It holds no slot, so it takes no feed lock.
        (&["add", "alpha", "groom"], "groom"),
    ] {
        let laptop = Laptop::with_herd(json!({}), rest).synced();
        laptop.make_repo_with_origin();
        let before = config_text(&laptop);
        let unfollow = || laptop.run(&["authority", "unfollow", "alpha"], "");

        let [started, met] = while_starting(&laptop, args, unfollow);

        succeeded(&started);
        let (out, err, code) = said(&met);
        assert_eq!(code, Some(1), "{args:?}: {out}{err}");
        assert!(err.contains("of alpha is starting here"), "{args:?}: {err}");
        assert_eq!(config_text(&laptop), before);
        let (_, err, code) = said(&unfollow());
        assert_eq!(code, Some(1), "{args:?}: {err}");
        let running = format!("runs members of alpha: {name};");
        assert!(err.contains(&running), "{args:?}: {err}");
    }
}

#[test]
fn the_first_unfollow_offline_drops_no_other_herd_and_says_its_list_may_lack_new_ones() {
    let laptop = Laptop::new(json!({})).synced();
    let key: [u8; 32] = Sha256::digest(URL).into();
    let prefix: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
    let copies = laptop.state().join("authority/cursors").join(prefix);
    let whole = fs::read_to_string(copies.join("alpha")).unwrap();
    fs::write(copies.join("beta"), &whole).unwrap();
    fs::write(copies.join("gamma"), &whole[..whole.len() / 2]).unwrap();
    let before = config_text(&laptop);

    let (out, err, code) = said(&laptop.run(&["authority", "unfollow", "alpha"], ""));
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("copy of gamma"), "{err}");
    assert_eq!(config_text(&laptop), before);

    fs::write(copies.join("gamma"), &whole).unwrap();
    let (out, err, code) = said(&laptop.run(&["authority", "unfollow", "alpha"], ""));
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(config_text(&laptop).contains("follow = [\"beta\", \"gamma\"]\n"));
    assert!(out.contains("published since"), "{out}");
    assert!(out.contains("loopherd authority follow <herd>"), "{out}");
}

#[test]
fn an_unfollowed_herds_members_that_ran_here_are_in_no_listing() {
    for own_herd in [true, false] {
        let laptop = Laptop::new(json!({})).synced();
        if own_herd {
            laptop.define("mine", "");
        }
        succeeded(&laptop.run(&["add", "alpha", "pr", "7"], ""));
        let report = ["report", "--as", "pr-7", "--kind", "done", "their-words"];
        succeeded(&laptop.run(&report, ""));
        succeeded(&laptop.run(&["retire", "pr-7"], ""));
        // Its lead's land waiter wrote to a mailbox no record is named for.
        let mut ledger = laptop.ledger();
        let mut lead = ledger["pr-7"].clone();
        lead["name"] = json!("lead-alpha-laptop");
        lead["role"] = json!("lead");
        ledger["lead-alpha-laptop"] = lead;
        fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
        let reports = laptop.state().join("reports");
        let land = reports.join("land+lead-alpha-laptop");
        fs::create_dir_all(&land).unwrap();
        fs::copy(
            reports.join("pr-7/mailbox.jsonl"),
            land.join("mailbox.jsonl"),
        )
        .unwrap();
        sent(&laptop);
        succeeded(&laptop.run(&["authority", "unfollow", "alpha"], ""));

        for args in [
            &["herds"][..],
            &["status", "--all"],
            &["reports"],
            &["reports", "--all"],
            &["stats"],
            &["watch", "--timeout", "1"],
        ] {
            let (out, err, _) = said(&laptop.run(args, ""));
            for word in ["alpha", "pr-7", "their-words"] {
                assert!(!out.contains(word), "{own_herd} {args:?}: {out}{err}");
            }
        }
    }
}

#[test]
fn follow_refuses_a_name_of_this_machines_own_and_says_when_it_changes_nothing() {
    let laptop = with_a_private_herd(json!({})).synced();
    let before = config_text(&laptop);

    let (_, err, code) = said(&laptop.run(&["authority", "follow", "mine"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("has a herd mine of its own"), "{err}");
    let (out, err, code) = said(&laptop.run(&["authority", "follow", "alpha"], ""));
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("follows every herd on"), "{out}");
    assert_eq!(config_text(&laptop), before);

    let (_, err, code) = said(&laptop.run(&["authority", "unfollow", "mine"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("doesn't follow a herd mine"), "{err}");

    let lead = json!({"lead-alpha-laptop": laptop_lead(Value::Null)});
    fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let in_lead = [("HERDR_PANE_ID", "w1:p-lead")];
    for verb in ["follow", "unfollow"] {
        let (_, err, code) = said(&laptop.run_in(&in_lead, &["authority", verb, "alpha"], ""));
        assert_eq!(code, Some(1), "{err}");
        assert!(
            err.contains("config.toml is the human's to change"),
            "{err}"
        );
    }
    assert_eq!(config_text(&laptop), before);

    // An embedded machine follows nothing.
    let embedded = embedded_with_the_herd();
    let (_, err, code) = said(&embedded.run(&["authority", "follow", "alpha"], ""));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("joined no authority"), "{err}");
}

/// A laptop whose private herd `mine` was being renamed to `fresh` when a kill
/// stopped it once the file had moved, for this loopherd's note of it, then an older one's.
fn stopped_renames() -> [Laptop; 2] {
    let moved = json!({"old": "mine", "new": "fresh", "prompts": [], "definition": "moved"});
    let older = json!({"old": "mine", "new": "fresh", "prompts": []});
    [moved, older].map(|note| {
        let laptop = with_a_private_herd(json!({})).synced();
        let herds = laptop.config().join("herds");
        fs::rename(herds.join("mine.toml"), herds.join("fresh.toml")).unwrap();
        fs::write(herds.join(".renaming.json"), note.to_string()).unwrap();
        laptop
    })
}

#[test]
fn a_private_herds_rename_stopped_once_its_file_moved_finishes_when_run_again() {
    for laptop in stopped_renames() {
        let (out, err, code) = said(&laptop.run(&["herd", "rename", "mine", "fresh"], ""));

        assert_eq!(code, Some(0), "{out}{err}");
        assert!(!laptop.config().join("herds/.renaming.json").exists());
    }
}

#[test]
fn a_private_herds_stopped_rename_finishes_though_its_old_name_is_a_followed_herds_by_now() {
    for laptop in stopped_renames() {
        // A sync since then took up the authority's herd `mine`.
        let cursors = files_under(laptop.state().join("authority/cursors"));
        let alpha = cursors.iter().find(|file| file.ends_with("alpha")).unwrap();
        fs::copy(alpha, alpha.with_file_name("mine")).unwrap();

        let (out, err, code) = said(&laptop.run(&["herd", "rename", "mine", "fresh"], ""));

        assert_eq!(code, Some(0), "{out}{err}");
        assert!(!laptop.config().join("herds/.renaming.json").exists());
        // With nothing left to finish, the name is the followed herd's again.
        let (_, err, code) = said(&laptop.run(&["herd", "rename", "mine", "other"], ""));
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains("runs on the herd's host"), "{err}");
    }
}

#[test]
fn a_mistyped_herd_isnt_taken_for_one_another_machine_has() {
    let laptop = with_a_private_herd(json!({})).synced();
    for args in [
        &["herd", "set", "mien", "max", "2"][..],
        &["herd", "remove", "mien"],
        &["herd", "rename", "mien", "fresh"],
    ] {
        let (_, err, code) = said(&laptop.run(args, ""));
        assert_eq!(code, Some(1), "{args:?}: {err}");
        assert!(err.contains("no herd mien here"), "{args:?}: {err}");
        assert!(!err.contains("runs on the herd's host"), "{args:?}: {err}");
    }
    let (_, err, _) = said(&laptop.run(&["herd", "remove", "alpha"], ""));
    assert!(err.contains("runs on the herd's host"), "{err}");
}
