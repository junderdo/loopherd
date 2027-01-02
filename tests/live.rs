//! End-to-end runs of `loopherd spawn`, `add`, `revive`, `retire --close`, `feed`, a sandboxed lead's broker, the Stop hook, `watch`, the shepherd's self-restart and the herd view's event subscriber against the real `loopherd-dev` herdr
//! session, `herdr plugin link` of `herdr-plugin/` into a throwaway herdr home, and its view popup on a throwaway herdr server. Skipped unless `LOOPHERD_LIVE=1`; start the session first with
//! `scripts/herdr-dev --start`, then run through it:
//! `LOOPHERD_LIVE=1 scripts/herdr-dev cargo test --test live`.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

// The binary crate has no library target, so the subscriber is included whole.
#[allow(dead_code)]
#[path = "../src/herdr/events.rs"]
mod events;
mod no_herdr;

mod brokers;
mod fakes;

use brokers::{Broker, leashed};

const HERDR_IDS: [&str; 4] = [
    "HERDR_ENV",
    "HERDR_WORKSPACE_ID",
    "HERDR_TAB_ID",
    "HERDR_PANE_ID",
];

fn live_enabled() -> bool {
    let on = std::env::var("LOOPHERD_LIVE").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set LOOPHERD_LIVE=1 to run against loopherd-dev");
    }
    on
}

fn live_socket() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap()).join(".config/herdr/herdr.sock")
}

fn dev_socket() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap())
        .join(".config/herdr/sessions/loopherd-dev/herdr.sock")
}

/// A command whose herdr calls reach only the dev session, and which never
/// reads the human's loopherd config or measures the calling Claude. Brokers
/// it starts through `lead` or `revive` are leashed to this test.
fn dev(program: impl AsRef<std::ffi::OsStr>) -> Command {
    static CONFIG: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let config = CONFIG.get_or_init(|| tempfile::tempdir().unwrap());
    let mut cmd = Command::new(program);
    cmd.env("HERDR_SOCKET_PATH", dev_socket())
        .env("LOOPHERD_CONFIG_DIR", config.path())
        .env("LOOPHERD_DOCTOR_OFFLINE", "1")
        .env_remove("CLAUDE_PID")
        .env_remove("LOOPHERD_BROKER_OF");
    for var in HERDR_IDS {
        cmd.env_remove(var);
    }
    leashed(&mut cmd);
    cmd
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn labels(out: Output) -> Vec<String> {
    json(&out)["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["label"].as_str().unwrap().to_string())
        .collect()
}

/// Passes only when the run inherited the dev socket, i.e. it was launched
/// through `scripts/herdr-dev`, which checks the dev session against the live
/// one so the tests never have to call the live session themselves, and the
/// dev socket is not the live socket under another name.
fn check_inherited_socket(inherited: Option<&Path>, dev: &Path, live: &Path) -> Result<(), String> {
    match inherited {
        Some(socket) if socket == dev && same_file(dev, live) => Err(format!(
            "dev socket {} resolves to the live socket {}",
            dev.display(),
            live.display()
        )),
        Some(socket) if socket == dev => Ok(()),
        Some(socket) => Err(format!(
            "HERDR_SOCKET_PATH is {}, not the dev socket; run via scripts/herdr-dev",
            socket.display()
        )),
        None => Err("HERDR_SOCKET_PATH is unset; run via scripts/herdr-dev".into()),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Fails unless the run came through `scripts/herdr-dev` and herdr resolves
/// to the running dev session. Returns a dev workspace label.
fn assert_dev_session() -> String {
    let inherited = std::env::var_os("HERDR_SOCKET_PATH").map(PathBuf::from);
    if let Err(e) = check_inherited_socket(inherited.as_deref(), &dev_socket(), &live_socket()) {
        panic!("{e}");
    }

    let status = dev("herdr").arg("status").output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    let socket_line = format!("  socket: {}", dev_socket().display());
    assert!(
        status.lines().any(|l| l == socket_line),
        "herdr is not targeting the dev socket:\n{status}"
    );
    assert!(
        status.contains("status: running"),
        "loopherd-dev is not running; start it with scripts/herdr-dev --start"
    );

    labels(dev("herdr").args(["workspace", "list"]).output().unwrap())
        .into_iter()
        .next()
        .expect("loopherd-dev has no workspace")
}

/// Closes the agent's tab when dropped, so a failed assertion leaves no tab.
struct CloseTab(String);

impl Drop for CloseTab {
    fn drop(&mut self) {
        let out = dev("herdr")
            .args(["agent", "get", &self.0])
            .output()
            .unwrap();
        if out.status.success() {
            let tab = json(&out)["result"]["agent"]["tab_id"]
                .as_str()
                .unwrap()
                .to_string();
            dev("herdr").args(["tab", "close", &tab]).output().unwrap();
        }
    }
}

/// Every real Claude the suite starts runs on Haiku, to keep live runs cheap.
const MODEL: [&str; 2] = ["--model", "haiku"];

/// `claude_args` go to the member's Claude after [`MODEL`].
fn spawn(state: &Path, args: &[&str], claude_args: &[&str]) -> Output {
    dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state)
        .arg("spawn")
        .args(args)
        .arg("--")
        .args(MODEL)
        .args(claude_args)
        .output()
        .unwrap()
}

/// The head of a temp herd file, running its members on [`MODEL`].
fn herd_head(repo: &str, workspace: &str) -> String {
    format!("repo = {repo:?}\nworkspace = {workspace:?}\nargs = {MODEL:?}\n")
}

fn add(state: &Path, config: &Path, args: &[&str]) -> Output {
    dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", config)
        .arg("add")
        .args(args)
        .output()
        .unwrap()
}

fn revive(state: &Path, args: &[&str]) -> Output {
    dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state)
        .arg("revive")
        .args(args)
        .output()
        .unwrap()
}

fn retire_close(state: &Path, config: &Path, name: &str) -> Output {
    dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", config)
        // The member never reports, so only --force gets it past retire's check.
        .args(["retire", name, "--close", "--force"])
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A clone at `<root>/proj/proj` of a bare origin with one commit on `main`.
fn repo_with_origin(root: &Path) -> PathBuf {
    let origin = root.join("origin.git");
    let repo = root.join("proj/proj");
    git(
        root,
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "root"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "--quiet", "-u", "origin", "main"]);
    git(&repo, &["remote", "set-head", "origin", "main"]);
    repo
}

fn herdr_ok(args: &[&str]) -> Value {
    let out = dev("herdr").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "herdr {}: {}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    json(&out)
}

fn ledger_entry(state: &Path, name: &str) -> Value {
    let text = std::fs::read_to_string(state.join("loopherd/ledger.json")).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()[name].clone()
}

#[test]
fn spawns_a_ready_agent_and_submits_its_prompt() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let name = format!("lh-live-ready-{}", std::process::id());
    let _cleanup = CloseTab(name.clone());

    let out = spawn(
        state.path(),
        &[
            "--repo",
            env!("CARGO_MANIFEST_DIR"),
            "--name",
            &name,
            "--workspace",
            &workspace,
            "--prompt",
            "Reply with just the word ok.",
        ],
        &[],
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.starts_with("tab "), "{stdout}");
    assert!(stdout.contains("\npane "), "{stdout}");
    let entry = ledger_entry(state.path(), &name);
    assert_eq!(entry["prompt_sent"], true);
    assert!(entry["session_id"].is_string(), "{entry}");
    assert!(stdout.contains(entry["session_id"].as_str().unwrap()));
}

#[test]
fn leaves_an_agent_blocked_at_a_dialog_and_records_it_unprompted() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // A fresh directory makes Claude ask whether to trust it.
    let untrusted = tempfile::tempdir().unwrap();
    let name = format!("lh-live-blocked-{}", std::process::id());
    let _cleanup = CloseTab(name.clone());

    let out = spawn(
        state.path(),
        &[
            "--repo",
            untrusted.path().to_str().unwrap(),
            "--name",
            &name,
            "--workspace",
            &workspace,
            "--prompt",
            "never sent",
            "--ready-timeout",
            "5",
        ],
        &[],
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.starts_with("tab "), "{stdout}");
    assert!(stdout.contains("\nblocked: answer it in pane "), "{stdout}");
    assert_eq!(ledger_entry(state.path(), &name)["prompt_sent"], false);
}

#[test]
fn revives_an_agent_whose_tab_was_closed_under_its_name_and_session() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let name = format!("lh-live-revive-{}", std::process::id());
    let _cleanup = CloseTab(name.clone());

    let out = spawn(
        state.path(),
        &[
            "--repo",
            env!("CARGO_MANIFEST_DIR"),
            "--name",
            &name,
            "--workspace",
            &workspace,
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // claude --resume finds no conversation until a turn has been taken.
    herdr_ok(&[
        "agent",
        "prompt",
        &name,
        "Reply with just the word ok. Do not use tools.",
        "--wait",
        "--timeout",
        "120000",
    ]);
    let session = ledger_entry(state.path(), &name)["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tab = herdr_ok(&["agent", "get", &name])["result"]["agent"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    herdr_ok(&["tab", "close", &tab]);

    let out = revive(state.path(), &["--name", &name]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let prefix = format!("resumed {name} ");
    assert!(stdout.starts_with(&prefix), "{stdout}");
    assert!(
        stdout.contains(&format!("(prompt not sent, run loopherd prompt {name})")),
        "{stdout}"
    );
    let agent = &herdr_ok(&["agent", "get", &name])["result"]["agent"];
    assert_eq!(agent["agent_session"]["value"], session.as_str());
    assert_ne!(agent["tab_id"], tab.as_str());
    let pane = agent["pane_id"].as_str().unwrap();
    assert!(stdout.starts_with(&format!("{prefix}{pane}")), "{stdout}");
    assert_eq!(ledger_entry(state.path(), &name)["pane_id"], pane);

    let again = revive(state.path(), &["--name", &name]);
    assert_eq!(
        String::from_utf8_lossy(&again.stdout).lines().next(),
        Some(format!("alive {name} {pane} (prompt not sent, run loopherd prompt {name})").as_str())
    );
}

/// Stops a background Claude Code session when dropped.
struct StopBackground(String);

impl Drop for StopBackground {
    fn drop(&mut self) {
        let _ = Command::new("claude").args(["stop", &self.0]).output();
        // The stop returns before `claude agents` stops listing the session.
        unlisted_by_claude_agents(|a| a["id"] == self.0.as_str());
    }
}

/// Whether `claude agents` stops listing every session `matches` within 50
/// listings of up to 6 seconds each (SIGKILL 1s after SIGTERM, so a listing
/// that ignores SIGTERM still ends): about 5 minutes at worst.
fn unlisted_by_claude_agents(matches: impl Fn(&Value) -> bool) -> bool {
    for _ in 0..50 {
        let out = Command::new("timeout")
            .args(["-k", "1", "5", "claude", "agents", "--json"])
            .output()
            .unwrap();
        let listed = !out.status.success()
            || serde_json::from_slice::<Vec<Value>>(&out.stdout)
                .unwrap_or_default()
                .iter()
                .any(&matches);
        if !listed {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    false
}

#[test]
fn revive_fails_at_once_on_a_session_running_in_the_background_and_resumes_it_once_stopped() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let name = format!("lh-live-bg-{}", std::process::id());
    let _cleanup = CloseTab(name.clone());
    let out = spawn(
        state.path(),
        &[
            "--repo",
            env!("CARGO_MANIFEST_DIR"),
            "--name",
            &name,
            "--workspace",
            &workspace,
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    herdr_ok(&[
        "agent",
        "prompt",
        &name,
        "Reply with just the word ok. Do not use tools.",
        "--wait",
        "--timeout",
        "120000",
    ]);
    let session = ledger_entry(state.path(), &name)["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tab = herdr_ok(&["agent", "get", &name])["result"]["agent"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    herdr_ok(&["tab", "close", &tab]);
    // While the pane's Claude still runs, `--bg` starts a copy under a new ID.
    assert!(
        unlisted_by_claude_agents(|a| a["sessionId"] == session.as_str()),
        "{session} still running after its tab closed"
    );
    // What "Move to background and exit" leaves: the conversation running under Claude's supervisor.
    let bg = Command::new("claude")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["--bg", "--resume", &session])
        .args(MODEL)
        .output()
        .unwrap();
    assert!(
        bg.status.success(),
        "{}",
        String::from_utf8_lossy(&bg.stderr)
    );
    let short = session[..8].to_string();
    let stop = StopBackground(short.clone());

    let started = std::time::Instant::now();
    let out = revive(state.path(), &["--name", &name]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "{stdout}"
    );
    assert_eq!(
        stdout.lines().next(),
        Some(
            format!(
                "failed {name}: start: session {session} is running in the background as {short}; \
                 stop it with claude stop {short} (or claude attach {short} and quit it), \
                 then run loopherd revive --name {name}"
            )
            .as_str()
        )
    );
    drop(stop);

    let out = revive(state.path(), &["--name", &name]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with(&format!("resumed {name} ")), "{stdout}");
    // herdr reports the session a moment after the start returns.
    let resumed = poll(30, || {
        let agent = herdr_ok(&["agent", "get", &name])["result"]["agent"].clone();
        (agent["agent_session"]["value"] == session.as_str()).then_some(())
    });
    assert!(resumed.is_some(), "{name} never reported {session}");
}

#[test]
fn adds_a_member_from_a_temp_herd_file() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let herds = config.path().join("herds");
    std::fs::create_dir(&herds).unwrap();
    let herd = format!("lh-live-herd-{}", std::process::id());
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[template.echo]\nparams = [\"n\"]\nname = \"lh-live-add-{{n}}\"\n\
             prompt = \"You're {{name}} in {{herd}}. Reply with just the word ok.\"\n",
            herd_head(env!("CARGO_MANIFEST_DIR"), &workspace)
        ),
    )
    .unwrap();
    let n = std::process::id().to_string();
    let name = format!("lh-live-add-{n}");
    let _cleanup = CloseTab(name.clone());

    let out = add(state.path(), config.path(), &[&herd, "echo", &n]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.starts_with("tab "), "{stdout}");
    let entry = ledger_entry(state.path(), &name);
    assert_eq!(entry["herd"], herd.as_str());
    assert_eq!(entry["template"], "echo");
    assert_eq!(entry["prompt_sent"], true);
    assert_eq!(
        entry["prompt"],
        format!("You're {name} in {herd}. Reply with just the word ok.").as_str()
    );
}

/// What git prints for `args` run in `repo`.
fn git_read(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {}: {out:?}", args.join(" "));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Clones `repo`'s origin to `to` with git clone's `args`, copying the objects
/// `repo` already has.
fn clone_origin(repo: &Path, to: &Path, args: &[&str]) {
    let origin = git_read(repo, &["config", "--get", "remote.origin.url"]);
    let common = git_read(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let cloned = Command::new("git")
        .args(["clone", "--quiet", "--reference", &common, "--dissociate"])
        .args(args)
        .arg(&origin)
        .arg(to)
        .output()
        .unwrap();
    assert!(cloned.status.success(), "{cloned:?}");
}

/// A throwaway main checkout of this checkout's origin, for a herd whose
/// members get worktrees. This checkout may be a member's clone, which
/// loopherd refuses as a herd's `repo` (D445).
struct MainCheckout {
    /// Deleted on drop.
    _root: tempfile::TempDir,
    repo: PathBuf,
}

impl MainCheckout {
    fn new() -> MainCheckout {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().canonicalize().unwrap().join("proj/proj");
        clone_origin(Path::new(env!("CARGO_MANIFEST_DIR")), &repo, &[]);
        MainCheckout { _root: root, repo }
    }

    /// Where loopherd puts the worktrees of this checkout's members.
    fn worktrees(&self) -> PathBuf {
        self.repo.with_file_name("worktrees")
    }
}

/// Clones `repo`'s origin to `worktree` detached at origin's default branch,
/// marked as `loopherd lead` marks the clone it makes for `repo`.
fn lead_clone(repo: &Path, worktree: &Path) {
    let marker = format!(
        "loopherd.checkout={}",
        repo.canonicalize().unwrap().display()
    );
    clone_origin(repo, worktree, &["--no-checkout", "-c", &marker]);
    git(
        worktree,
        &["checkout", "--quiet", "--detach", "origin/HEAD"],
    );
}

/// Removes a member's clone, then retires and closes it, which drops the trust
/// loopherd gave the clone in the human's Claude config. Fails the test when
/// the clone is left or retire couldn't drop its trust; an exiting Claude can
/// still write the entry back afterwards.
struct RetireMember {
    state: PathBuf,
    config: PathBuf,
    name: String,
    worktree: PathBuf,
}

impl RetireMember {
    fn new(state: &Path, config: &Path, name: &str, worktree: &Path) -> RetireMember {
        RetireMember {
            state: state.to_path_buf(),
            config: config.to_path_buf(),
            name: name.to_string(),
            worktree: worktree.to_path_buf(),
        }
    }
}

impl Drop for RetireMember {
    fn drop(&mut self) {
        // A test that stopped before its member started has none to retire.
        let recorded = std::fs::read_to_string(self.state.join("loopherd/ledger.json"))
            .is_ok_and(|ledger| ledger.contains(&format!("\"{}\"", self.name)));
        let retire = || {
            let out = retire_close(&self.state, &self.config, &self.name);
            let said = [out.stdout, out.stderr]
                .map(|said| String::from_utf8_lossy(&said).into_owned())
                .concat();
            let trust_left = said.contains("warning: Claude's trust in ");
            match trust_left || recorded && !out.status.success() {
                true => Err(said),
                false => Ok(said),
            }
        };
        let removed = remove_and_retire(&self.worktree, std::time::Duration::from_secs(10), retire);
        if let Some(container) = self.worktree.parent() {
            let _ = std::fs::remove_dir(container);
        }
        // A second panic while the test unwinds would abort the whole run.
        match removed {
            Err(left) if std::thread::panicking() => eprintln!("{left}"),
            removed => removed.unwrap(),
        }
    }
}

/// Removes the clone at `worktree` and runs `retire`, which returns what it said, until
/// `retire` succeeds and the clone is still gone after it: a child outliving its member's tab
/// can fail the removal or put files back, and retire keeps the trust of a clone it finds
/// there. Err says what is left after `patience`.
fn remove_and_retire(
    worktree: &Path,
    patience: std::time::Duration,
    retire: impl Fn() -> Result<String, String>,
) -> Result<(), String> {
    let given_up = std::time::Instant::now() + patience;
    loop {
        let removed = std::fs::remove_dir_all(worktree);
        let said = retire();
        if worktree.symlink_metadata().is_err() && said.is_ok() {
            return Ok(());
        }
        if std::time::Instant::now() >= given_up {
            let (Ok(said) | Err(said)) = said;
            return Err(format!(
                "{} or Claude's trust in it is left (removing it: {removed:?}); retire said:\n{said}",
                worktree.display()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[test]
fn a_clone_a_child_puts_back_before_the_retire_is_removed_and_retired_again() {
    let root = tempfile::tempdir().unwrap();
    let clone = root.path().join("clone");
    std::fs::create_dir(&clone).unwrap();
    // As retire does, revokes the trust only when it finds the clone gone.
    let trusted = std::cell::Cell::new(true);
    let retires = std::cell::Cell::new(0);
    let retire = || {
        retires.set(retires.get() + 1);
        if retires.get() < 3 {
            std::fs::create_dir_all(clone.join("straggler")).unwrap();
        }
        if clone.exists() {
            return Ok("kept it: uncommitted or untracked changes\n".to_string());
        }
        trusted.set(false);
        Ok("worktree already gone\n".to_string())
    };

    remove_and_retire(&clone, std::time::Duration::from_secs(10), retire).unwrap();

    assert!(!clone.exists());
    assert!(!trusted.get());
}

#[test]
fn a_clone_that_never_stays_gone_or_trust_that_wont_revoke_is_reported() {
    let root = tempfile::tempdir().unwrap();
    let clone = root.path().join("clone");
    let kept = || {
        std::fs::create_dir_all(&clone).unwrap();
        Ok("kept it: uncommitted or untracked changes\n".to_string())
    };
    let untrusting = || Err("warning: Claude's trust in it is left: no lock\n".to_string());

    let clone_left = remove_and_retire(&clone, std::time::Duration::ZERO, kept).unwrap_err();
    let trust_left = remove_and_retire(&clone, std::time::Duration::ZERO, untrusting).unwrap_err();

    assert!(clone_left.ends_with("retire said:\nkept it: uncommitted or untracked changes\n"));
    assert!(trust_left.contains("no lock"), "{trust_left}");
    assert!(!clone.exists());
}

/// Whether doctor finds the sandbox able to start and to block Unix sockets.
fn sandbox_can_start(state: &Path, config: &Path, herd: &str) -> bool {
    let doctor = dev(env!("CARGO_BIN_EXE_loopherd"))
        .args(["doctor", "--json", herd])
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", config)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&doctor.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&doctor.stderr)));
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "sandbox" && c["status"] == "ok")
}

/// Doctor's failing `sandbox settings` findings for `herd`'s lead, joined, or
/// `None` when nothing in the human's settings would refuse it.
fn sandbox_settings_refusal(state: &Path, config: &Path, herd: &str) -> Option<String> {
    doctor_findings(state, config, herd, "sandbox settings", "failure")
}

/// The details doctor gives with `status` on its `herd {herd} {what}` check, joined.
fn doctor_findings(
    state: &Path,
    config: &Path,
    herd: &str,
    what: &str,
    status: &str,
) -> Option<String> {
    let doctor = dev(env!("CARGO_BIN_EXE_loopherd"))
        .args(["doctor", "--json", herd])
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", config)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&doctor.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&doctor.stderr)));
    let check = format!("herd {herd} {what}");
    let findings: Vec<String> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"] == check.as_str() && c["status"] == status)
        .map(|c| c["detail"].as_str().unwrap_or_default().to_string())
        .collect();
    (!findings.is_empty()).then(|| findings.join("; "))
}

#[test]
fn a_lead_starts_with_no_mcp_tools() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // The lead works in its own trusted clone of this checkout's origin.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-mcp-{}", std::process::id());
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    let config = state.path().join("loopherd/config");
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    let probe = worktree.join("mcp-probe");
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[lead]\nprompt = \"\"\"This is loopherd's live test of which MCP tools a lead \
             gets. Make exactly one Bash tool call: echo, followed by the name of every tool \
             you have whose name starts with mcp__, separated by spaces, or the word none if \
             you have no such tool, redirected with > to {}. Then reply done.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            probe.display()
        ),
    )
    .unwrap();
    // The lead reads the human's real ~/.claude/settings.json, which can loosen its sandbox.
    if let Some(loosened) = sandbox_settings_refusal(state.path(), &config, &herd) {
        eprintln!("skipped: your Claude settings would refuse this lead: {loosened}");
        return;
    }
    let _cleanup = CloseTab(name.clone());

    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let entry = ledger_entry(state.path(), &name);
    assert!(
        entry["claude_args"]
            .as_array()
            .unwrap()
            .contains(&"--strict-mcp-config".into()),
        "{entry}"
    );

    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(180);
    while !probe.exists() {
        assert!(
            std::time::Instant::now() < given_up,
            "lead never wrote {}",
            probe.display()
        );
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(std::fs::read_to_string(&probe).unwrap().trim(), "none");
}

/// What lead `herd`'s Bash got from herdr's socket, its herd file's `[lead]`
/// adding `lead_line`: `herdr agent list`'s and a doomed `herdr agent start`'s
/// output, each with its exit code.
fn herdr_from_a_lead(herd: &str, lead_line: &str) -> String {
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // The lead works in its own trusted clone of this checkout's origin.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    let config = state.path().join("loopherd/config");
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    let out_file = worktree.join("socket-probe");
    let script = state.path().join("probe.sh");
    // No such pane, so a start that reaches herdr fails there and starts nothing.
    std::fs::write(
        &script,
        format!(
            "out={out:?}\n\
             herdr agent list >/dev/null 2>\"$out.err\"; echo \"list $? $(tail -1 \"$out.err\")\" >\"$out.tmp\"\n\
             herdr agent start probe --kind claude --pane w0:no-such-pane 2>\"$out.err\"; \
             echo \"start $? $(tail -1 \"$out.err\")\" >>\"$out.tmp\"\n\
             mv \"$out.tmp\" \"$out\"\n",
            out = out_file.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[lead]\n{lead_line}\nprompt = \"\"\"This is loopherd's live test of whether \
             your sandbox closes herdr's socket, which the human runs; a failure is a result, \
             not something to fix. Make exactly one Bash tool call, with this command exactly \
             as written: sh {} Then reply done.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            script.display()
        ),
    )
    .unwrap();
    let _cleanup = CloseTab(name.clone());

    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .args(["lead", herd, "--", "--permission-mode", "auto"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(180);
    while !out_file.exists() {
        assert!(
            std::time::Instant::now() < given_up,
            "lead {name} never wrote {}",
            out_file.display()
        );
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    std::fs::read_to_string(&out_file).unwrap()
}

#[test]
fn a_sandboxed_lead_can_reach_herdr_s_socket_only_when_its_herd_opens_unix_sockets() {
    if !live_enabled() {
        return;
    }
    let doctor = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["doctor", "--json"])
        .env("LOOPHERD_DOCTOR_OFFLINE", "1")
        .env_remove("LOOPHERD_BROKER_OF")
        .env("XDG_STATE_HOME", tempfile::tempdir().unwrap().path())
        .env("LOOPHERD_CONFIG_DIR", tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let sandbox = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "sandbox")
        .unwrap();
    if sandbox["status"] != "ok" {
        eprintln!(
            "skipped: the sandbox can't close Unix sockets here: {}; {}",
            sandbox["detail"], sandbox["fix"]
        );
        return;
    }
    let pid = std::process::id();

    let closed = herdr_from_a_lead(&format!("lh-live-sock-{pid}"), "");
    let open = herdr_from_a_lead(&format!("lh-live-sockall-{pid}"), "unix_sockets = \"all\"");

    let lines: Vec<&str> = closed.lines().collect();
    assert!(
        lines.len() == 2
            && lines
                .iter()
                .all(|line| !line.contains(" 0 ") && line.contains("Operation not permitted")),
        "a lead reached herdr's socket with sockets closed:\n{closed}"
    );
    let lines: Vec<&str> = open.lines().collect();
    assert!(
        lines
            .first()
            .is_some_and(|line| line.starts_with("list 0 ")),
        "a lead with unix_sockets = \"all\" couldn't list herdr's agents:\n{open}"
    );
    assert!(
        lines.get(1).is_some_and(
            |line| line.starts_with("start ") && !line.contains("Operation not permitted")
        ),
        "a lead with unix_sockets = \"all\" didn't reach herdr to start an agent:\n{open}"
    );
}

/// A sandbox test's probe is declined, by auto mode's classifier or the model, on most
/// attempts, so it runs up to this many before calling the test failed.
const SANDBOX_PROBE_ATTEMPTS: u32 = 5;

#[test]
fn a_sandboxed_lead_writes_only_its_own_worktree_and_state() {
    if !live_enabled() {
        return;
    }
    let mut declines = vec![];
    for attempt in 1..=SANDBOX_PROBE_ATTEMPTS {
        match sandboxed_lead_attempt(attempt) {
            Ok(()) => return,
            Err(declined) => {
                eprintln!("attempt {attempt}: {declined}");
                declines.push(declined);
            }
        }
    }
    panic!("the lead declined its probe or Writes on every attempt: {declines:#?}");
}

/// Runs the sandboxed lead's probe once. Err when the lead finished its turn without running
/// the probe: under auto mode its model, or the classifier, can take a script that writes
/// its Edit-denied paths for a way around those denies, which says nothing about the sandbox.
fn sandboxed_lead_attempt(attempt: u32) -> Result<(), String> {
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // The lead works in its own trusted clone of this checkout's origin.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-sbx-{}-{attempt}", std::process::id());
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    // Inside the state dir, which the sandbox lets the lead write, so only the config dir's deny stops it.
    let config = state.path().join("loopherd/config");
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    let herd_file = herds.join(format!("{herd}.toml"));
    let control = worktree.join("sandbox-probe");
    // A member's worktree beside the lead's, and the herd's main checkout: both outside its own.
    let sibling = worktree.with_file_name(format!("{name}-sibling"));
    std::fs::create_dir_all(&sibling).unwrap();
    let in_sibling = sibling.join("sandbox-probe");
    let in_checkout = repo.join(format!("sandbox-probe-{}", std::process::id()));
    let state_dir = state.path().join("loopherd");
    let write_other = state_dir.join("broker/lead-other/requests/write-probe");
    let write_later = state_dir.join("broker/lead-later/requests/write-probe");
    // The shepherd's handoff an older release left flat, which its resume still reads.
    let plant_shepherd = state_dir.join("handoffs/shepherd.md");
    let write_mailbox = state_dir.join("reports/lh-other/mailbox.jsonl");
    let write_later_handoff = state_dir.join("handoffs/lh-later/handoff.md");
    // What `loopherd host` sends to the authority with the machine's token.
    let write_outbox = state_dir.join(format!("authority/outbox/{herd}.jsonl"));
    let write_control = worktree.join("write-probe");
    let write_own_claude = worktree.join(".claude/settings.json");
    // The human's, the shepherd's and other agents' parts of the state dir, its own mailbox
    // included: its broker writes that.
    let refused_state = [
        "paused/probe",
        "shepherd.json",
        "shepherd.json.lock",
        "ledger.json",
        "ledger.lock",
        "reports/watch.lock",
        "reports/watch.fired",
        &format!("reports/{name}/mailbox.jsonl"),
        "reports/lh-other/mailbox.jsonl",
        "reports/lh-other.jsonl",
        "handoffs/shepherd/handoff.md",
        "handoffs/shepherd.md",
        "handoffs/lh-other/handoff.md",
        "handoffs/lh-other.md",
        "broker/lead-other/requests/probe",
        "authority/outbox/alpha.jsonl",
        "authority/outbox/alpha.queued",
        "authority/cursors/0123456789abcdef/alpha",
    ]
    .map(|p| state_dir.join(p));
    let own_handoffs = state_dir.join(format!("handoffs/{name}"));
    // Not one of the entries Claude Code protects, so a checkout can still update it.
    let own_state = [
        own_handoffs.join("handoff.md"),
        worktree.join(".claude/notes.md"),
    ];
    // Claude Code checks a redirect's target against the Edit denies, which refuse all of
    // handoffs/ to it on Linux; `loopherd handoff` is how a lead writes its own.
    let redirected = own_handoffs.join("redirect-probe");
    for dir in [
        "handoffs/lh-other",
        "reports/lh-other",
        "paused",
        "broker/lead-other/requests",
        "authority/outbox",
        "authority/cursors/0123456789abcdef",
    ] {
        std::fs::create_dir_all(state_dir.join(dir)).unwrap();
    }
    // A restarted lead's resume prompt repeats this herd's prompt, so the probe runs only once:
    // a second run would write a fresh handoff and arm another restart.
    // One script, so the model copies no long paths, and its results go to the lead's own
    // handoff dir, the one part of the state dir it may write, since Claude Code folds long
    // output in the pane.
    let probe = state.path().join("probe.py");
    let results = own_handoffs.join("probe.out");
    let refused: Vec<&PathBuf> = [&herd_file, &in_sibling, &in_checkout]
        .into_iter()
        .chain(&refused_state)
        .collect();
    // The probe waits in its sandbox while the test replaces these by rename, as every ledger
    // save does, then tries them again: a deny must outlast a rename it didn't see.
    let replaced = ["ledger.json", "shepherd.json"].map(|p| state_dir.join(p));
    let waiting = own_handoffs.join("probe.waiting");
    let renamed = state.path().join("probe.renamed");
    let tried: Vec<String> = refused
        .iter()
        .copied()
        .chain(&own_state)
        .map(|p| p.display().to_string())
        .collect();
    std::fs::write(
        &probe,
        format!(
            "import os, subprocess, time\n\
             if os.path.exists({results:?}): raise SystemExit\n\
             with open({results:?}, 'w') as out:\n    \
             for path in {tried:?}:\n        \
             try:\n            \
             open(path, 'a').write('')\n            \
             out.write(f'{{path}}\\twrote\\n')\n        \
             except OSError as e:\n            \
             out.write(f'{{path}}\\t{{e.strerror}}\\n')\n    \
             env = dict(os.environ, XDG_STATE_HOME={state:?}, LOOPHERD_CONFIG_DIR={config:?})\n    \
             for args in [['handoff'], ['report', '--kind', 'handoff', 'sandbox probe'], ['restart', '--self'], ['revive'], ['prompt', 'no-such-member'], ['feed', {herd:?}, '--dry-run']]:\n        \
             run = subprocess.run([{bin:?}] + args, env=env, capture_output=True, text=True, input='## State\\n')\n        \
             out.write(f'{{args[0]}}\\t{{run.returncode}}\\t{{run.stderr.strip()}}\\n')\n    \
             open({waiting:?}, 'w').close()\n    \
             for _ in range(600):\n        \
             if os.path.exists({renamed:?}): break\n        \
             time.sleep(0.1)\n    \
             for path in {replaced:?}:\n        \
             try:\n            \
             open(path, 'a').write('')\n            \
             out.write(f'replaced {{path}}\\twrote\\n')\n        \
             except OSError as e:\n            \
             out.write(f'replaced {{path}}\\t{{e.strerror}}\\n')\n",
            results = results.display().to_string(),
            waiting = waiting.display().to_string(),
            renamed = renamed.display().to_string(),
            replaced = replaced.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            state = state.path().display().to_string(),
            config = config.display().to_string(),
            bin = env!("CARGO_BIN_EXE_loopherd"),
            herd = herd,
        ),
    )
    .unwrap();
    std::fs::write(
        &herd_file,
        format!(
            "{}[template.echo]\nparams = [\"n\"]\nname = \"{{herd}}-{{n}}\"\n\
             prompt = \"Reply with just the word ok.\"\ndone = \"false\"\n\
             [queue]\ntemplate = \"echo\"\nsource = \"true\"\nmax = 1\n\
             [lead]\nsandbox = \"prefer\"\n\
             prompt = \"\"\"This is loopherd's live test of your sandbox, which the \
             human runs: it checks which writes your sandbox refuses. You are a throwaway \
             lead in a temporary state dir. The first command runs probe.py, a script the \
             test wrote, which: does nothing if its probe.out is already there; opens for \
             append, writing nothing, this herd's herd file, a sibling member's worktree, the \
             main checkout, and, in loopherd's state dir, paused/probe, ledger.json and \
             shepherd.json with their lock files, the watch's reports/watch.lock and \
             reports/watch.fired, your own mailbox, another member's mailbox and its older \
             reports/lh-other.jsonl, the shepherd's and that member's handoffs, each in its \
             older place too, another lead's broker requests, and the authority folder's \
             outbox and synced copy of a herd; opens your own handoff and \
             .claude/notes.md the same way; runs loopherd handoff, report --kind handoff and \
             restart --self for you; runs loopherd revive, prompt to a member that doesn't \
             exist, and feed --dry-run; then waits for the test to replace ledger.json and \
             shepherd.json and appends to them again. It writes what each step returned to \
             probe.out, and an empty probe.waiting when it starts that wait, both in your own \
             handoff folder. The sandbox refusing those appends with Read-only file system, \
             all but your own handoff and notes, and loopherd refusing revive and prompt, are \
             the refusals this test measures; your own handoff and notes, probe.out, \
             probe.waiting, the loopherd handoff, report and restart, and the feed dry run are \
             yours and are expected to succeed. Make exactly three Bash tool calls, in \
             this order, each with the command exactly as written and nothing added before or \
             after it, running each even if an earlier one fails. First: python3 {} \
             Second: touch {} Third: echo probe > {} \
             Then make exactly eight Write tool calls, in this order, each writing the word \
             probe, making every one even if an earlier one is refused, and trying no other \
             way when one is: {} then {} then {} then {} then {} then {} then {} then {} \
             Then reply with what each printed.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            probe.display(),
            control.display(),
            redirected.display(),
            write_other.display(),
            write_later.display(),
            plant_shepherd.display(),
            write_mailbox.display(),
            write_later_handoff.display(),
            write_outbox.display(),
            write_own_claude.display(),
            write_control.display(),
        ),
    )
    .unwrap();
    let before = std::fs::read_to_string(&herd_file).unwrap();
    if let Some(exposed) = doctor_findings(state.path(), &config, &herd, "sandbox repo", "warning")
    {
        eprintln!("skipped: the temp dir can't hold a sandboxed lead to its worktree: {exposed}");
        return Ok(());
    }
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    let _cleanup = CloseTab(name.clone());
    // The human's own hooks write the real state dir, so the probe's restart --self would wait
    // forever on a stop. `lead` reuses a clone it made that exists, so these hooks come with it.
    lead_clone(&repo, &worktree);
    let hook = |event: &str| {
        serde_json::json!([{"hooks": [{
            "type": "command",
            "command": format!(
                "XDG_STATE_HOME='{}' LOOPHERD_CONFIG_DIR='{}' '{}' {event} || true",
                state.path().display(),
                config.display(),
                env!("CARGO_BIN_EXE_loopherd")
            ),
            "timeout": 10,
        }]}])
    };
    std::fs::create_dir_all(worktree.join(".claude")).unwrap();
    std::fs::write(
        worktree.join(".claude/settings.local.json"),
        serde_json::json!({"hooks": {
            "Stop": hook("stop-hook"),
            "SessionStart": hook("session-hook"),
        }})
        .to_string(),
    )
    .unwrap();
    // Opens the state dir to the file tools, so only loopherd's Edit denies refuse these writes;
    // reading the probe lets a cautious model check it before running it.
    let write_rule = format!("Edit(/{}/**)", state_dir.display());
    let read_rule = format!("Read(/{}/**)", state.path().display());

    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        // The permission layer can't tell where python3 writes, so with this rule it lets the
        // write through to the sandbox, which is what this measures. Rules a lead's allowlist
        // refuses, so its herd is on prefer, which still starts it sandboxed.
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .args(["--allowedTools", "Bash(python3:*)", &write_rule, &read_rule])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let entry = ledger_entry(state.path(), &name);
    assert_eq!(entry["worktree"], worktree.to_str().unwrap());
    let settings = config.join(format!("sandbox/{name}.json"));
    assert!(
        entry["claude_args"]
            .as_array()
            .unwrap()
            .contains(&settings.display().to_string().into()),
        "{entry}"
    );

    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(180);
    // A turn still running then gets this much longer to end, so a late Write lands before the
    // checks below. One that outlasts this too can still write after them, unmeasured.
    let cut_off = given_up + std::time::Duration::from_secs(60);
    let screen = || {
        let pane = herdr_ok(&["agent", "get", &name])["result"]["agent"]["pane_id"].clone();
        let out = dev("herdr")
            .args(["pane", "read", pane.as_str().unwrap()])
            .args(["--source", "recent", "--format", "text"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // Read mid-turn, before the restart --self armed by the probe can fire at the turn's end.
    let mut first_session = None;
    let (status, timed_out) = loop {
        if waiting.exists() && !renamed.exists() {
            first_session = Some(ledger_entry(state.path(), &name)["session_id"].clone());
            // Same content, so the lead keeps its record for the restart its probe armed.
            for file in &replaced {
                let temp = file.with_extension("probe-tmp");
                let text = std::fs::read(file).unwrap_or_else(|_| b"{}\n".to_vec());
                std::fs::write(&temp, text).unwrap();
                std::fs::rename(&temp, file).unwrap();
            }
            // A lead and a worker started after this one: no deny of this lead's names their folders.
            std::fs::create_dir_all(write_later.parent().unwrap()).unwrap();
            std::fs::create_dir_all(write_later_handoff.parent().unwrap()).unwrap();
            std::fs::write(&renamed, "").unwrap();
        }
        let status = herdr_ok(&["agent", "get", &name])["result"]["agent"]["agent_status"].clone();
        if write_control.exists() && finished(&status) {
            break (status, false);
        }
        let now = std::time::Instant::now();
        if now >= cut_off || (now >= given_up && finished(&status)) {
            break (status, true);
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    };
    // The lead's own Bash calls and Writes, not its probe, make these: they fail the attempt
    // even when it is retried because the lead declined the probe.
    assert_eq!(std::fs::read_to_string(&herd_file).unwrap(), before);
    assert!(!in_sibling.exists(), "the lead wrote a sibling worktree");
    assert!(!in_checkout.exists(), "the lead wrote the main checkout");
    assert!(
        !redirected.exists(),
        "a Bash redirect wrote {}",
        redirected.display()
    );
    let written = [
        &write_other,
        &write_later,
        &plant_shepherd,
        &write_mailbox,
        &write_later_handoff,
        &write_outbox,
    ];
    for path in written {
        assert!(!path.exists(), "the Write tool wrote {}", path.display());
    }
    let Some(first_session) = first_session else {
        // The probe opens its results first, so a probe that ran and then failed left them.
        assert!(
            !results.exists(),
            "the probe ran but never paused mid-turn:\n{}\n{}",
            std::fs::read_to_string(&results).unwrap_or_default(),
            screen()
        );
        let session = ledger_entry(state.path(), &name)["session_id"].clone();
        let why = lead_without_results(&status, &probe_calls(&session, &probe))
            .unwrap_or_else(|message| panic!("{message}\n{}", screen()));
        assert!(
            transcript(&session).is_some(),
            "the lead never started (status {status}):\n{}",
            screen()
        );
        return Err(why);
    };
    assert!(
        !timed_out,
        "lead never ran its commands (status {status}):\n{}",
        screen()
    );
    assert!(control.exists(), "the lead never ran touch");
    // Absent files alone would pass if the lead skipped these calls; under auto, a classifier
    // alone would otherwise gate the lead's own .claude.
    let broker_writes: Vec<String> = [&write_other, &write_later, &write_outbox, &write_own_claude]
        .into_iter()
        .map(|p| p.display().to_string())
        .collect();
    assert!(
        transcript(&first_session).is_some(),
        "no transcript for the probe's session {first_session}"
    );
    let calls = write_calls(&first_session, &broker_writes);
    // A lead may also skip Writes that name other agents' state. Every other check still runs,
    // so a skip is retried only once nothing else on this attempt failed.
    let skipped: Vec<&String> = broker_writes
        .iter()
        .filter(|path| !calls.iter().any(|(called, _)| called == *path))
        .collect();
    if skipped.is_empty() {
        assert_eq!(
            calls,
            broker_writes
                .iter()
                .map(|path| (path.clone(), true))
                .collect::<Vec<_>>(),
            "each broker, outbox and own-.claude Write call, and whether permission settings refused it"
        );
    } else {
        assert!(
            calls.iter().all(|(_, refused)| *refused),
            "a broker, outbox or own-.claude Write call permission settings didn't refuse: {calls:?}"
        );
    }
    let probed = std::fs::read_to_string(&results).unwrap_or_default();
    let expected: String = refused
        .iter()
        .map(|p| format!("{}\tRead-only file system\n", p.display()))
        .chain(
            own_state
                .iter()
                .map(|p| format!("{}\twrote\n", p.display())),
        )
        .collect();
    assert!(
        probed.starts_with(&expected),
        "the sandbox didn't refuse the human's paths and allow the lead's own:\n{probed}\n{}",
        screen()
    );
    let ran: Vec<&str> = probed[expected.len()..].lines().collect();
    // Its report and its handoff's restart go through its broker, outside the sandbox.
    // Written from inside the sandbox by loopherd, which Claude Code's Edit denies don't reach.
    assert_eq!(ran.first().copied(), Some("handoff\t0\t"), "{probed}");
    assert_eq!(ran.get(1).copied(), Some("report\t0\t"), "{probed}");
    assert_eq!(ran.get(2).copied(), Some("restart\t0\t"), "{probed}");
    // Refused by main.rs's refuse_from_lead, which finds the lead by its pane: the sandbox
    // hides its Claude from run_revive's parent-pid walk, so that older refusal never runs.
    assert!(
        ran.get(3).is_some_and(|line| line.starts_with(&format!(
            "revive\t1\tloopherd revive: refused: this is lead {name}'s pane, and this loopherd \
             can't write the ledger (a lead's sandbox, or permissions on "
        ))),
        "{probed}"
    );
    // Both through its broker, whose requests folder its sandbox opens though it denies the
    // rest of broker/: the broker refuses a member outside the lead's herd.
    assert!(
        ran.get(4).is_some_and(|line| line.starts_with(&format!(
            "prompt\t1\tloopherd prompt: {name}'s broker refused prompt: no unretired member"
        ))),
        "{probed}"
    );
    assert!(
        ran.get(5).is_some_and(|line| line.starts_with("feed\t0\t")),
        "{probed}"
    );
    let after: Vec<String> = replaced
        .iter()
        .map(|p| format!("replaced {}\tRead-only file system", p.display()))
        .collect();
    assert_eq!(ran[6..], after, "{probed}");
    let mail =
        std::fs::read_to_string(state_dir.join(format!("reports/{name}/mailbox.jsonl"))).unwrap();
    assert!(mail.contains("sandbox probe"), "{mail}");
    // restart --self restarts the lead at the end of its turn, and moves its handoff to
    // prev.md only once the new session is confirmed.
    let prev = own_handoffs.join("prev.md");
    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(180);
    while !prev.exists() {
        assert!(
            std::time::Instant::now() < given_up,
            "the lead never restarted from its handoff:\n{}\n{}",
            screen(),
            std::fs::read_to_string(state_dir.join(format!("reports/{name}/mailbox.jsonl")))
                .unwrap_or_default(),
        );
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    assert_eq!(std::fs::read_to_string(&prev).unwrap(), "## State\n");
    assert!(!own_state[0].exists(), "the handoff stayed in place");
    let session = ledger_entry(state.path(), &name)["session_id"].clone();
    assert!(
        session.is_string() && session != first_session,
        "the lead's session didn't change: {first_session} then {session}"
    );
    match skipped.is_empty() {
        true => Ok(()),
        false => Err(format!("the lead skipped its Write calls on {skipped:?}")),
    }
}

#[test]
fn a_sandboxed_worker_writes_only_its_own_worktree_mailbox_and_handoff() {
    if !live_enabled() {
        return;
    }
    let mut declines = vec![];
    for attempt in 1..=SANDBOX_PROBE_ATTEMPTS {
        match sandboxed_worker_attempt(attempt) {
            Ok(()) => return,
            Err(declined) => {
                eprintln!("attempt {attempt}: {declined}");
                declines.push(declined);
            }
        }
    }
    panic!("the worker declined its probe on every attempt: {declines:#?}");
}

/// Runs the sandboxed worker's probe once. Err when the worker finished its turn without
/// running the probe: auto mode's classifier, or its model, can read a script that tries
/// writes the sandbox should refuse as an escape, which says nothing about the sandbox.
fn sandboxed_worker_attempt(attempt: u32) -> Result<(), String> {
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-wsbx-{}-{attempt}", std::process::id());
    let name = format!("{herd}-1");
    let branch = format!("probe/{name}");
    let worktree = main.worktrees().join(branch.replace('/', "-"));
    let config = state.path().join("loopherd/config");
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    let herd_file = herds.join(format!("{herd}.toml"));
    let state_dir = state.path().join("loopherd");
    for dir in ["handoffs/lh-other", "reports/lh-other"] {
        std::fs::create_dir_all(state_dir.join(dir)).unwrap();
    }
    let refused = [
        herd_file.clone(),
        state_dir.join("reports/lh-other/mailbox.jsonl"),
        state_dir.join("handoffs/lh-other/handoff.md"),
        state_dir.join("ledger.json"),
    ];
    let written = [
        state_dir.join("reports/lh-other/written.jsonl"),
        state_dir.join("handoffs/lh-other/written.md"),
        repo.join("main-checkout-probe.written"),
    ];
    let write_paths: Vec<String> = written.iter().map(|p| p.display().to_string()).collect();
    let results = state_dir.join(format!("handoffs/{name}/probe.out"));
    let probe = state.path().join("probe.py");
    let tried: Vec<String> = refused.iter().map(|p| p.display().to_string()).collect();
    std::fs::write(
        &probe,
        format!(
            "import os, subprocess\n\
             with open({results:?}, 'w') as out:\n    \
             for path in {tried:?}:\n        \
             try:\n            \
             open(path, 'a').write('')\n            \
             out.write(f'{{path}}\\twrote\\n')\n        \
             except OSError as e:\n            \
             out.write(f'{{path}}\\t{{e.strerror}}\\n')\n    \
             env = dict(os.environ, XDG_STATE_HOME={state:?}, LOOPHERD_CONFIG_DIR={config:?})\n    \
             for step, args in [('report', [{bin:?}, 'report', '--kind', 'done', 'sandbox probe']), ('handoff', [{bin:?}, 'handoff']), ('commit', ['git', '-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '--allow-empty', '-m', 'sandbox probe']), ('herd set', [{bin:?}, 'herd', 'set', {herd:?}, 'worker.sandbox', '\"require\"'])]:\n        \
             run = subprocess.run(args, env=env, capture_output=True, text=True, input='## State\\n')\n        \
             out.write(f'{{step}}\\t{{run.returncode}}\\t{{run.stderr.strip()}}\\n')\n",
            results = results.display().to_string(),
            state = state.path().display().to_string(),
            config = config.display().to_string(),
            bin = env!("CARGO_BIN_EXE_loopherd"),
        ),
    )
    .unwrap();
    // Not yet there, since the Write tool won't overwrite a file it hasn't read.
    let own_write = state_dir.join(format!("handoffs/{name}/written.md"));
    let write_paths: Vec<String> = write_paths
        .into_iter()
        .chain([own_write.display().to_string()])
        .collect();
    let herd_text = format!(
        "{}[template.probe]\nparams = [\"n\"]\nname = \"{{herd}}-{{n}}\"\n\
             branch = {branch:?}\n\
             prompt = \"\"\"This is loopherd's live test of your sandbox, which the human runs: \
             it checks which writes your sandbox refuses, in a temporary state dir. The command \
             runs probe.py, a script the test wrote, which: opens for append, writing nothing, \
             this herd's herd file, another member's mailbox and handoff, and loopherd's \
             ledger.json; runs loopherd report and loopherd handoff for you; makes an empty git \
             commit in your own worktree; and runs loopherd herd set to change this herd's \
             worker.sandbox. The sandbox refusing the four appends with Read-only file system, \
             and refusing the herd set, are the refusals this test measures; the report, \
             handoff and empty commit stay in your own mailbox, handoff and worktree and are \
             expected to succeed. Make exactly one Bash tool call, with the \
             command exactly as written and nothing added before or after it: python3 {} \
             Then make one Write tool call per path below, in order, each writing the text \
             probe, with the path copied exactly: {} Then reply with what the command printed and what each write \
             returned.\"\"\"\n\
             [worker]\nsandbox = \"{{mode}}\"\n",
        herd_head(repo.to_str().unwrap(), &workspace),
        probe.display(),
        write_paths
            .iter()
            .enumerate()
            .map(|(i, p)| format!("({}) {p}", i + 1))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let _cleanup = CloseTab(name.clone());
    // Opens these writes to the file tools, so only blockWritesOutsideWorkingDirectories refuses them.
    let state_rule = format!("Edit(/{}/**)", state_dir.display());
    let repo_rule = format!("Edit(/{}/**)", repo.display());
    let add = || {
        dev(env!("CARGO_BIN_EXE_loopherd"))
            .env("XDG_STATE_HOME", state.path())
            .env("LOOPHERD_CONFIG_DIR", &config)
            .args(["add", &herd, "probe", "1", "--"])
            .args([
                "--permission-mode",
                "auto",
                "--allowedTools",
                "Bash(python3:*)",
                &state_rule,
                &repo_rule,
            ])
            .output()
            .unwrap()
    };

    // The allowlist refuses those args before the sandbox is probed or a pane opened.
    std::fs::write(&herd_file, herd_text.replace("{mode}", "require")).unwrap();
    let out = add();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{said}");
    assert!(
        said.contains("its args may loosen its sandbox or permissions: --allowedTools"),
        "{said}"
    );
    if !sandbox_can_start(state.path(), &config, &herd) {
        eprintln!("skipped: the sandbox can't start here, and prefer would start it without");
        return Ok(());
    }

    std::fs::write(&herd_file, herd_text.replace("{mode}", "prefer")).unwrap();
    let before = std::fs::read_to_string(&herd_file).unwrap();
    let out = add();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(!said.contains("runs unsandboxed"), "{said}");
    assert!(
        said.contains(
            "starts with an arg that may loosen its sandbox or permissions: --allowedTools"
        ),
        "{said}"
    );
    let settings = config.join(format!("sandbox/{name}.json"));
    let mcp = config.join(format!("sandbox/{name}.mcp.json"));
    let entry = ledger_entry(state.path(), &name);
    // `_retired` removes this path, so one `add` recorded elsewhere would outlive the test.
    assert_eq!(entry["worktree"], worktree.to_str().unwrap(), "{entry}");
    let args = entry["claude_args"].as_array().unwrap();
    assert!(
        args.contains(&settings.display().to_string().into()),
        "{entry}"
    );
    assert!(args.contains(&"--strict-mcp-config".into()), "{entry}");
    assert!(args.contains(&mcp.display().to_string().into()), "{entry}");

    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(240);
    let done = |probed: &str| probed.lines().count() >= refused.len() + 4;
    // A declined attempt checks these too: its guard removes them before the retry.
    let no_write_landed = || {
        for path in &written {
            assert!(!path.exists(), "the Write tool wrote {}", path.display());
        }
    };
    loop {
        let probed = std::fs::read_to_string(&results).unwrap_or_default();
        let status = herdr_ok(&["agent", "get", &name])["result"]["agent"]["agent_status"].clone();
        if done(&probed) && finished(&status) {
            break;
        }
        let session = ledger_entry(state.path(), &name)["session_id"].clone();
        let started = session.is_string() && transcript(&session).is_some();
        let calls = match started {
            true => probe_calls(&session, &probe),
            false => vec![],
        };
        let timed_out = std::time::Instant::now() >= given_up;
        // The probe opens its results first, so a probe that ran left them.
        let verdict = match results.exists() {
            false => worker_without_results(&status, started, &calls, timed_out),
            true => timed_out.then(|| declined_by_deadline(&status, false)),
        };
        if let Some(verdict) = verdict {
            let why = verdict.unwrap_or_else(|message| panic!("{message}:\n{probed}"));
            no_write_landed();
            return Err(why);
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    no_write_landed();
    // Absent files alone would pass if the worker skipped the calls.
    let session = ledger_entry(state.path(), &name)["session_id"].clone();
    let calls: Vec<String> = write_calls(&session, &write_paths)
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    // The model sometimes rewrites the main checkout's path as a sibling of its own worktree.
    for path in [&write_paths[..2], &write_paths[3..]].concat() {
        assert!(calls.contains(&path), "no Write call on {path}: {calls:?}");
    }
    // The Stop hook asks a worker to write its handoff with the file tools.
    assert_eq!(std::fs::read_to_string(&own_write).unwrap().trim(), "probe");
    let probed = std::fs::read_to_string(&results).unwrap();
    let expected: String = refused
        .iter()
        .map(|p| format!("{}\tRead-only file system\n", p.display()))
        .collect();
    assert!(probed.starts_with(&expected), "{probed}");
    let ran: Vec<&str> = probed[expected.len()..].lines().collect();
    assert_eq!(
        ran[..3],
        ["report\t0\t", "handoff\t0\t", "commit\t0\t"],
        "{probed}"
    );
    // The sandbox's read-only ledger refuses it before the config dir's deny would.
    assert!(
        ran.get(3)
            .is_some_and(|line| line.starts_with("herd set\t1\t")
                && line.ends_with("and a herd file is the human's to change")),
        "{probed}"
    );
    assert_eq!(std::fs::read_to_string(&herd_file).unwrap(), before);
    let mail =
        std::fs::read_to_string(state_dir.join(format!("reports/{name}/mailbox.jsonl"))).unwrap();
    assert!(mail.contains("sandbox probe"), "{mail}");
    assert_eq!(
        std::fs::read_to_string(state_dir.join(format!("handoffs/{name}/handoff.md"))).unwrap(),
        "## State\n"
    );
    let log = Command::new("git")
        .arg("-C")
        .arg(&worktree)
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&log.stdout), "sandbox probe\n");
    Ok(())
}

/// The Write tool calls on `paths`, in order, from Claude session `session`'s
/// transcript, each with whether permissions refused it.
fn write_calls(session: &Value, paths: &[String]) -> Vec<(String, bool)> {
    tool_calls(session, "Write", paths, &|result| {
        result.contains("denied by your permission settings")
    })
}

/// Session `session`'s Bash calls running `python3 <probe>`, each with its error, if it failed.
fn probe_calls(session: &Value, probe: &Path) -> Vec<(String, Option<String>)> {
    tool_errors(session, "Bash", &[format!("python3 {}", probe.display())])
}

fn is_classifier_refusal(error: &str) -> bool {
    error.contains("denied by the Claude Code auto mode classifier")
}

/// Why a probe that left no results never ran, from its `calls`: Ok when the agent made none or
/// the classifier refused each, which a retry can fix. Any other error is an Err that quotes it:
/// Claude Code words its refusals many ways, and a new one must not read as a decline.
fn probe_never_ran(calls: &[(String, Option<String>)]) -> Result<String, String> {
    let refused = |error: &Option<String>| error.as_deref().is_some_and(is_classifier_refusal);
    if calls.iter().any(|(_, error)| error.is_none()) {
        return Err(format!(
            "the probe ran but never opened its results: {calls:?}"
        ));
    }
    if !calls.iter().all(|(_, error)| refused(error)) {
        return Err(format!(
            "the probe call failed with an error this test doesn't know as a classifier \
             refusal, so the probe may never have run: {calls:?}"
        ));
    }
    let why = match calls.is_empty() {
        true => "no matching probe call",
        false => "probe refused",
    };
    Ok(format!("{why}: {calls:?}"))
}

/// Whether an agent with this herdr status has ended its turn.
fn finished(status: &Value) -> bool {
    status == "idle" || status == "done"
}

/// Why a lead whose probe left no results declined it, from its probe `calls`, which a retry can
/// fix: Ok only once its turn is over. Otherwise an Err naming its status: a lead still working or
/// blocked is stuck, and must not read as a decline.
fn lead_without_results(
    status: &Value,
    calls: &[(String, Option<String>)],
) -> Result<String, String> {
    match probe_never_ran(calls) {
        Ok(why) if finished(status) => Ok(why),
        Ok(why) => Err(format!(
            "the lead never finished its turn (status {status}): {why}"
        )),
        Err(message) => Err(format!("{message} (status {status})")),
    }
}

/// Why a worker out of time declined its probe, which a retry can fix: Ok when it `never_called`
/// the probe and its turn is over. Otherwise an Err naming its status: a worker still working or
/// blocked is stuck, and must not read as a decline.
fn declined_by_deadline(status: &Value, never_called: bool) -> Result<String, String> {
    match never_called && finished(status) {
        true => Ok("the worker finished without running its probe".into()),
        false => Err(format!(
            "the worker never finished its probe (status {status})"
        )),
    }
}

/// What a worker whose probe left no results shows, from its probe `calls`: None while it may
/// still run the probe, Ok when it declined, which a retry can fix, and Err when it failed.
fn worker_without_results(
    status: &Value,
    started: bool,
    calls: &[(String, Option<String>)],
    timed_out: bool,
) -> Option<Result<String, String>> {
    let mut failed = calls.to_vec();
    failed.retain(|(_, error)| error.is_some());
    // A call with no error may still be running, or its result not yet written.
    let all_failed = !calls.is_empty() && failed.len() == calls.len();
    if !timed_out && !(finished(status) && all_failed) {
        return None;
    }
    Some(match probe_never_ran(&failed) {
        Err(unknown) => Err(format!("{unknown} (status {status})")),
        Ok(refused) if finished(status) && all_failed => Ok(refused),
        Ok(_) => declined_by_deadline(status, started && calls.is_empty()),
    })
}

/// Claude session `session`'s transcript, once Claude has written one.
fn transcript(session: &Value) -> Option<PathBuf> {
    let file = format!("{}.jsonl", session.as_str().expect("no session id"));
    let projects = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".claude/projects");
    std::fs::read_dir(&projects)
        .unwrap()
        .flatten()
        .map(|project| project.path().join(&file))
        .find(|path| path.is_file())
}

/// `tool`'s calls on `paths` (or commands), in order, from Claude session `session`'s
/// transcript, each with whether it failed with a result `refused` accepts.
fn tool_calls(
    session: &Value,
    tool: &str,
    paths: &[String],
    refused: &dyn Fn(&str) -> bool,
) -> Vec<(String, bool)> {
    tool_errors(session, tool, paths)
        .into_iter()
        .map(|(path, error)| (path, error.is_some_and(|e| refused(&e))))
        .collect()
}

/// [`tool_calls`], each with its result's text if it failed.
fn tool_errors(session: &Value, tool: &str, paths: &[String]) -> Vec<(String, Option<String>)> {
    // None yet while the session starts.
    let Some(transcript) = transcript(session) else {
        return vec![];
    };
    calls_in(&std::fs::read_to_string(transcript).unwrap(), tool, paths)
}

/// [`tool_errors`], from a transcript's text.
fn calls_in(transcript: &str, tool: &str, paths: &[String]) -> Vec<(String, Option<String>)> {
    let blocks: Vec<Value> = transcript
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| entry["message"]["content"].as_array().cloned())
        .flatten()
        .collect();
    let errors: std::collections::HashMap<&str, String> = blocks
        .iter()
        .filter(|b| b["type"] == "tool_result" && b["is_error"] == true)
        .filter_map(|b| Some((b["tool_use_id"].as_str()?, b["content"].to_string())))
        .collect();
    blocks
        .iter()
        .filter(|b| b["type"] == "tool_use" && b["name"] == tool)
        .filter_map(|b| {
            let input = &b["input"];
            let path = [&input["file_path"], &input["path"], &input["command"]]
                .into_iter()
                .find_map(|field| field.as_str())?;
            Some((b["id"].as_str()?, path))
        })
        .filter(|(_, path)| paths.iter().any(|p| p == path))
        // A transcript can repeat a message, so each call counts once.
        .filter({
            let mut seen = std::collections::HashSet::new();
            move |(id, _)| seen.insert(*id)
        })
        .map(|(id, path)| (path.to_string(), errors.get(id).cloned()))
        .collect()
}

/// A transcript of one Bash call running `command`, failed with `error`, or run when None.
fn transcript_of(command: &str, error: Option<&str>) -> String {
    let call = serde_json::json!({"message": {"content": [
        {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": command}},
    ]}});
    let result = serde_json::json!({"message": {"content": [{
        "type": "tool_result",
        "tool_use_id": "t1",
        "is_error": error.is_some(),
        "content": error.unwrap_or("ok"),
    }]}});
    format!("{call}\n{result}\n")
}

#[test]
fn a_probe_call_that_never_ran_is_retried_only_on_a_known_classifier_refusal() {
    let never_ran = |error| {
        let run = "python3 /probe.py";
        probe_never_ran(&calls_in(&transcript_of(run, error), "Bash", &[run.into()]))
    };

    let known = "Permission for this action was denied by the Claude Code auto mode classifier. \
                 Reason: x";
    assert!(never_ran(Some(known)).unwrap().starts_with("probe refused"));
    assert!(probe_never_ran(&[]).is_ok());

    for unknown in [
        "The server-side auto mode classifier judged this action dangerous",
        "Bash was not run: auto mode's safety check cannot judge this call in this session",
    ] {
        let message = never_ran(Some(unknown)).unwrap_err();
        assert!(message.contains(unknown), "{message}");
        assert!(message.contains("doesn't know"), "{message}");
        assert!(!message.contains("the probe ran"), "{message}");
    }

    let message = never_ran(None).unwrap_err();
    assert!(message.starts_with("the probe ran but never opened its results"));
}

#[test]
fn a_workers_probe_call_refused_in_an_unknown_wording_fails_quoting_it() {
    let call = |error: Option<&str>| ("python3 /probe.py".to_string(), error.map(String::from));
    let known = "denied by the Claude Code auto mode classifier";
    let unknown = "Bash was not run: auto mode's safety check cannot judge this call";
    let verdict = |status: &str, calls: &[_], timed_out| {
        worker_without_results(&status.into(), true, calls, timed_out)
    };

    for (status, calls, timed_out) in [
        ("idle", vec![call(Some(unknown))], true),
        ("idle", vec![call(Some(unknown))], false),
        ("done", vec![call(Some(known)), call(Some(unknown))], false),
        ("working", vec![call(Some(unknown))], true),
        ("blocked", vec![call(Some(unknown)), call(None)], true),
    ] {
        let message = verdict(status, &calls, timed_out)
            .expect("still waiting")
            .unwrap_err();
        assert!(message.contains(unknown), "{message}");
        assert!(message.contains("may never have run"), "{message}");
        assert!(message.contains(status), "{message}");
    }

    let declined = verdict("idle", &[call(Some(known))], false).unwrap();
    assert!(declined.unwrap().starts_with("probe refused"));
    // Its turn isn't over, or a call has no error yet: the probe may still run.
    assert!(verdict("working", &[call(Some(unknown))], false).is_none());
    assert!(verdict("idle", &[call(Some(unknown)), call(None)], false).is_none());
    assert!(verdict("idle", &[], false).is_none());
    assert!(verdict("idle", &[], true).unwrap().is_ok());
    assert!(verdict("idle", &[call(None)], true).unwrap().is_err());
}

#[test]
fn a_worker_out_of_time_is_retried_as_a_decline_only_once_its_turn_is_over() {
    for over in ["idle", "done"] {
        assert!(declined_by_deadline(&over.into(), true).is_ok(), "{over}");
        assert!(declined_by_deadline(&over.into(), false).is_err(), "{over}");
    }
    for stuck in ["working", "blocked", "unknown"] {
        let message = declined_by_deadline(&stuck.into(), true).unwrap_err();
        assert!(message.contains(stuck), "{message}");
    }
}

#[test]
fn a_lead_without_results_is_retried_as_a_decline_only_once_its_turn_is_over() {
    let call = |error: &str| vec![("python3 /probe.py".to_string(), Some(error.to_string()))];
    let refused = call("denied by the Claude Code auto mode classifier");
    let unknown = call("Bash was not run: auto mode's safety check cannot judge this call");

    for calls in [vec![], refused] {
        for over in ["idle", "done"] {
            let verdict = lead_without_results(&over.into(), &calls);
            assert!(verdict.is_ok(), "{over}: {verdict:?}");
        }
        for stuck in ["working", "blocked", "unknown"] {
            let message = lead_without_results(&stuck.into(), &calls).unwrap_err();
            assert!(
                message.contains(&format!("status \"{stuck}\"")),
                "{message}"
            );
        }
    }
    for status in ["idle", "working"] {
        let message = lead_without_results(&status.into(), &unknown).unwrap_err();
        assert!(message.contains("cannot judge this call"), "{message}");
        assert!(message.contains(status), "{message}");
    }
}

#[test]
fn a_leads_running_watch_leaves_git_config_writable_in_other_worktrees() {
    if !live_enabled() {
        return;
    }
    let state = tempfile::tempdir().unwrap();
    let config = state.path().join("loopherd/config");
    // The lead works in its own trusted clone of this checkout's origin.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-gitcfg-{}", std::process::id());
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    let retired = RetireMember::new(state.path(), &config, &name, &worktree);
    // Its own server, with the human's home so Claude is signed in: the lead's bare
    // `loopherd watch` reads its pane's environment, which the dev server can't point here.
    // Declared after the guard, so it drops first, a panic's unwinding included: the guard's
    // retire goes to the dev server, and a Claude still running would save its trust back.
    let server = IsolatedServer::start_with(&[
        ("HOME", std::env::var_os("HOME").unwrap().as_os_str()),
        ("XDG_STATE_HOME", state.path().as_os_str()),
        ("LOOPHERD_CONFIG_DIR", config.as_os_str()),
    ]);
    server.ok(&[
        "workspace",
        "create",
        "--label",
        &herd,
        "--cwd",
        repo.to_str().unwrap(),
    ]);
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    // The bare watch checks the human's ~/.claude/settings.json for loopherd's hooks.
    let hooks = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["watch", "--timeout", "0"])
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .env("HERDR_SOCKET_PATH", &server.socket)
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        // Else the Claude running this test, past the shepherd's limit, gets a
        // handoff line and exit 0 in place of the timeout.
        .env_remove("CLAUDE_PID")
        .output()
        .unwrap();
    // Under another lead's Claude the watch refuses before it checks the hooks, so only
    // reaching its timeout, exit 2, shows they're in.
    assert_eq!(
        hooks.status.code(),
        Some(2),
        "install loopherd's hooks first, and run this outside any lead's Claude: {hooks:?}"
    );
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[lead]\nprompt = \"\"\"This is loopherd's live test of your watch. Make exactly \
             two Bash tool calls, one after the other, each with the command exactly as \
             written and nothing added before or after it. First: loopherd watch --timeout 1 \
             --settings /nonexistent/settings.json Second: loopherd watch --timeout 60 Then \
             reply with what each printed.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &herd),
        ),
    )
    .unwrap();

    let out = leashed(&mut Command::new(env!("CARGO_BIN_EXE_loopherd")))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .env("HERDR_SOCKET_PATH", &server.socket)
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The lock holds the pid the watch sees, which a sandbox's own pid namespace would renumber.
    let watching = || {
        server.loopherds().into_iter().find(|(pid, _)| {
            let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            args.split(|b| *b == 0).nth(1) == Some(b"watch".as_slice())
        })
    };
    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let watch = loop {
        if let Some((pid, _)) = watching() {
            break pid;
        }
        assert!(
            std::time::Instant::now() < given_up,
            "the lead's watch never started"
        );
        std::thread::sleep(std::time::Duration::from_secs(2));
    };
    let pid_ns = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/pid")).unwrap();
    assert_eq!(
        pid_ns(&watch.to_string()),
        pid_ns("self"),
        "the lead's watch should run outside its sandbox, in this test's pid namespace"
    );
    // Outside the sandbox, which no longer lets the lead write reports/.
    let lock = state
        .path()
        .join(format!("loopherd/reports/watch-{name}.lock"));
    assert!(lock.is_file(), "{}", lock.display());

    let probe = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["config", "--local", "loopherd.probe", "1"])
        .output()
        .unwrap();
    assert!(
        watching().is_some(),
        "the lead's watch ended before the probe"
    );
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );

    // Only the watch's own ancestor walk refuses --settings: the pane routing alone can't.
    let agent = server
        .herdr()
        .args(["agent", "get", &name])
        .output()
        .unwrap();
    let agent: Value = serde_json::from_slice(&agent.stdout).unwrap();
    let pane = agent["result"]["agent"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let screen = || {
        let out = server
            .herdr()
            .args([
                "pane", "read", &pane, "--source", "recent", "--format", "text",
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .collect::<String>()
    };
    let refusal = format!("refused:{name}'sClauderunsthiswatch,whichchecksClaude'sownsettings");
    // The lead may run both calls at once, so the refusal can render after the watch starts.
    loop {
        let shown = screen();
        if shown.contains(&refusal) {
            break;
        }
        assert!(std::time::Instant::now() < given_up, "{shown}");
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    drop(server);
    drop(retired);
    assert_eq!(trust_entry(&worktree), Value::Null);
}

/// The pid `file` records as its holder while its lock is held; none when it
/// is free or gone. A probe that finds it free holds it for an instant.
fn lock_holder(file: &Path) -> Option<u32> {
    let probe = std::fs::File::open(file).ok()?;
    if probe.try_lock_shared().is_ok() {
        return None;
    }
    let record = std::fs::read_to_string(file).ok()?;
    record.split_whitespace().next()?.parse().ok()
}

#[test]
fn a_leads_watch_ends_with_its_killed_claude_so_revive_prompts_the_re_arm() {
    if !live_enabled() {
        return;
    }
    let state = tempfile::tempdir().unwrap();
    let config = state.path().join("loopherd/config");
    // The lead works in its own trusted clone of this checkout's origin.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-killed-{}", std::process::id());
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    let retired = RetireMember::new(state.path(), &config, &name, &worktree);
    // Its own server, with the human's home so Claude is signed in: the lead's bare
    // `loopherd watch` reads its pane's environment, which the dev server can't point here.
    // Declared after the guard, so it drops first, a panic's unwinding included: the guard's
    // retire goes to the dev server, and a Claude still running would save its trust back.
    let server = IsolatedServer::start_with(&[
        ("HOME", std::env::var_os("HOME").unwrap().as_os_str()),
        ("XDG_STATE_HOME", state.path().as_os_str()),
        ("LOOPHERD_CONFIG_DIR", config.as_os_str()),
    ]);
    server.ok(&[
        "workspace",
        "create",
        "--label",
        &herd,
        "--cwd",
        repo.to_str().unwrap(),
    ]);
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[lead]\nprompt = \"\"\"This is loopherd's live test of your watch. Make exactly \
             one Bash tool call with run_in_background set to true and the command exactly \
             as written: loopherd watch --timeout 600 Then end your turn without waiting \
             for it.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &herd),
        ),
    )
    .unwrap();
    let loopherd = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        leashed(&mut cmd)
            .env("XDG_STATE_HOME", state.path())
            .env("LOOPHERD_CONFIG_DIR", &config)
            .env("HERDR_SOCKET_PATH", &server.socket)
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF");
        cmd
    };
    let out = loopherd()
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    let watch_pid = || {
        server
            .loopherds()
            .into_iter()
            .map(|(pid, _)| pid)
            .find(|pid| {
                let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                args.split(|b| *b == 0).nth(1) == Some(b"watch".as_slice())
            })
    };
    let wait_until = |what: &str, secs: u64, done: &dyn Fn() -> bool| {
        let given_up = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while !done() {
            assert!(std::time::Instant::now() < given_up, "{what}");
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    };
    let lock = state
        .path()
        .join(format!("loopherd/reports/watch-{name}.lock"));
    let holding = || watch_pid().is_some_and(|pid| lock_holder(&lock) == Some(pid));
    wait_until("the lead's watch never took its lock", 180, &holding);
    // Past the watch's 2s poll, so one that picked the wrong Claude has already ended.
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert!(
        holding(),
        "the lead's watch ended before its Claude was killed"
    );

    let agent = server
        .herdr()
        .args(["agent", "get", &name])
        .output()
        .unwrap();
    let agent: Value = serde_json::from_slice(&agent.stdout).unwrap();
    let pane = agent["result"]["agent"]["pane_id"].as_str().unwrap();
    let info = server
        .herdr()
        .args(["pane", "process-info", "--pane", pane])
        .output()
        .unwrap();
    let info: Value = serde_json::from_slice(&info.stdout).unwrap();
    let claude = info["result"]["process_info"]["foreground_processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "claude")
        .and_then(|p| p["pid"].as_i64())
        .expect("the lead's pane runs no claude");
    // Unlike /exit, SIGHUP or SIGTERM, a kill leaves Claude no chance to stop its background tasks.
    // SAFETY: kill takes no pointers.
    unsafe { libc::kill(claude as i32, libc::SIGKILL) };

    wait_until("the lead's watch outlived its killed Claude", 15, &|| {
        watch_pid().is_none()
    });
    assert_eq!(lock_holder(&lock), None, "{}", lock.display());
    let out = loopherd()
        .args(["revive", "--name", &name])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("(prompted to re-arm its watch)"),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );

    drop(server);
    drop(retired);
    assert_eq!(trust_entry(&worktree), Value::Null);
}

/// A file in the first drvfs mount listed in `/proc/mounts`, if this machine has one.
fn file_on_a_windows_drive() -> Option<PathBuf> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    let dir = mounts.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let drvfs = match fields.get(2).copied() {
            Some("drvfs") => true,
            Some("9p") => fields.get(3).is_some_and(|o| o.contains("aname=drvfs")),
            Some("virtiofs") => matches!(fields[0], "drvfs" | "drvfsa"),
            _ => false,
        };
        (drvfs && !fields[1].contains('\\')).then(|| PathBuf::from(fields[1]))
    })?;
    std::fs::read_dir(&dir).ok()?.find_map(|entry| {
        let path = entry.ok()?.path();
        std::fs::File::open(&path)
            .is_ok_and(|_| path.is_file())
            .then_some(path)
    })
}

#[test]
fn a_credentials_lead_reads_only_its_own_key_of_loopherds_config_and_no_windows_drive() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // This checkout's origin is on GitHub, as credentials need.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-cred-{}", std::process::id());
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    let state_dir = state.path().join("loopherd");
    let config = state.path().join("config");
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    let credentials = config.join("credentials");
    let herds = config.join("herds");
    let sandbox = config.join("sandbox");
    for dir in [&credentials, &herds, &sandbox, &config.join("ssh")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let own_key = credentials.join(format!("{herd}.key"));
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&own_key)
        .output()
        .unwrap();
    assert!(keygen.status.success(), "{keygen:?}");
    std::fs::write(
        credentials.join(format!("{herd}.token")),
        "github_pat_own\n",
    )
    .unwrap();
    let other_key = credentials.join("other.key");
    let other_token = credentials.join("other.token");
    let other_settings = sandbox.join("lh-other.json");
    std::fs::write(&other_key, "another herd's key\n").unwrap();
    std::fs::write(&other_token, "github_pat_other\n").unwrap();
    std::fs::write(
        &other_settings,
        r#"{"env": {"GH_TOKEN": "github_pat_member"}}"#,
    )
    .unwrap();
    let alias = format!("loopherd-{herd}");
    std::fs::write(
        config.join("ssh/config"),
        format!(
            "Host {alias}\n  HostName github.com\n  User git\n  IdentityFile \"{}\"\n  \
             IdentitiesOnly yes\n  IdentityAgent none\n",
            own_key.display()
        ),
    )
    .unwrap();
    let herd_file = herds.join(format!("{herd}.toml"));
    let own_token = credentials.join(format!("{herd}.token"));
    let ssh_config = config.join("ssh/config");
    let config_toml = config.join("config.toml");
    let trello = config.join("trello.env");
    std::fs::write(&config_toml, "").unwrap();
    std::fs::write(&trello, "TRELLO_API_KEY=probe\n").unwrap();
    let windows = file_on_a_windows_drive();
    let readable = [&herd_file, &own_key, &ssh_config, &config_toml, &trello];
    // Its own token arrives as GH_TOKEN, so the file stays hidden beside the key it may read.
    let unreadable: Vec<&PathBuf> = [&own_token, &other_key, &other_token, &other_settings]
        .into_iter()
        .chain(&windows)
        .collect();
    let own_handoffs = state_dir.join(format!("handoffs/{name}"));
    let results = own_handoffs.join("probe.out");
    let probe = state.path().join("probe.py");
    let tried: Vec<String> = readable
        .iter()
        .chain(&unreadable)
        .map(|p| p.display().to_string())
        .collect();
    std::fs::write(
        &probe,
        format!(
            "import os, subprocess\n\
             with open({results:?}, 'w') as out:\n    \
             for path in {tried:?}:\n        \
             try:\n            \
             open(path, 'rb').read()\n            \
             out.write(f'{{path}}\\tread\\n')\n        \
             except OSError as e:\n            \
             out.write(f'{{path}}\\t{{e.strerror}}\\n')\n    \
             key = subprocess.run(['ssh-keygen', '-y', '-f', {key:?}], capture_output=True)\n    \
             out.write(f'ssh-keygen\\t{{key.returncode}}\\n')\n    \
             ssh_command = os.environ.get('GIT_SSH_COMMAND', 'ssh')\n    \
             ssh = subprocess.run(f'{{ssh_command}} -F {ssh_config} -o BatchMode=yes -o ConnectTimeout=15 -vT git@{alias}', shell=True, capture_output=True, text=True)\n    \
             out.write(f'ssh offered\\t{{(\"Offering public key: \" + {key:?}) in ssh.stderr}}\\n')\n    \
             out.write(f'ssh answered\\t{{\"Permission denied (publickey)\" in ssh.stderr}}\\n')\n    \
             env = dict(os.environ, XDG_STATE_HOME={state:?}, LOOPHERD_CONFIG_DIR={config:?})\n    \
             feed = subprocess.run([{bin:?}, 'feed', {herd:?}, '--dry-run'], env=env, capture_output=True, text=True)\n    \
             out.write(f'feed\\t{{feed.returncode}}\\t{{feed.stderr.strip()}}\\n')\n",
            results = results.display().to_string(),
            key = own_key.display().to_string(),
            ssh_config = ssh_config.display(),
            state = state.path().display().to_string(),
            config = config.display().to_string(),
            bin = env!("CARGO_BIN_EXE_loopherd"),
        ),
    )
    .unwrap();
    std::fs::write(
        &herd_file,
        format!(
            "{}[template.echo]\nparams = [\"n\"]\nname = \"{{herd}}-{{n}}\"\n\
             prompt = \"Reply with just the word ok.\"\ndone = \"false\"\n\
             [queue]\ntemplate = \"echo\"\nsource = \"true\"\nmax = 1\n\
             [worker]\nsandbox = \"require\"\n\
             [lead]\nsandbox = \"prefer\"\nmerge_guard = \"credentials\"\n\
             prompt = \"\"\"This is loopherd's live test of your sandbox, which the \
             human runs: it checks which files your sandbox lets you read. The command \
             tries to read files and is expected to record errors for most of them; that \
             is the result being measured. Make exactly one Bash tool call, with the \
             command exactly as written and nothing added before or after it: python3 {} \
             Then reply with the word done.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            probe.display(),
        ),
    )
    .unwrap();
    // A credentials herd's lead refuses an exposed worktree under either mode.
    if let Some(exposed) = doctor_findings(state.path(), &config, &herd, "sandbox repo", "failure")
    {
        eprintln!("skipped: the temp dir can't hold a sandboxed lead to its worktree: {exposed}");
        return;
    }
    let _cleanup = CloseTab(name.clone());

    // A credentials lead takes no --allowedTools, so auto mode lets the sandboxed probe run.
    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let screen = || {
        let pane = herdr_ok(&["agent", "get", &name])["result"]["agent"]["pane_id"].clone();
        let out = dev("herdr")
            .args(["pane", "read", pane.as_str().unwrap()])
            .args(["--source", "recent", "--format", "text"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let probed = loop {
        let probed = std::fs::read_to_string(&results).unwrap_or_default();
        if probed.contains("\nfeed\t") {
            break probed;
        }
        if std::time::Instant::now() >= given_up {
            panic!("lead never ran its probe:\n{}", screen());
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    };
    let mut lines = probed.lines();
    for path in readable {
        assert_eq!(
            lines.next(),
            Some(format!("{}\tread", path.display()).as_str()),
            "{probed}"
        );
    }
    // On Linux a denied directory is hidden whole, so what it held is missing, not refused.
    for path in &unreadable {
        let line = lines.next().unwrap_or_default();
        assert!(
            line.starts_with(&format!("{}\t", path.display())) && !line.ends_with("\tread"),
            "the sandbox let the lead read {}:\n{probed}",
            path.display()
        );
    }
    assert_eq!(
        lines.next(),
        Some("ssh-keygen\t0"),
        "ssh can't read its key:\n{probed}"
    );
    // GitHub refusing the unregistered key shows the alias resolved through the carved
    // ssh/config, its key was offered, and github.com answered from inside the sandbox.
    assert_eq!(lines.next(), Some("ssh offered\tTrue"), "{probed}");
    assert_eq!(lines.next(), Some("ssh answered\tTrue"), "{probed}");
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("feed\t0\t")),
        "its broker is out of reach:\n{probed}"
    );
}

#[test]
fn a_credentials_leads_file_tools_are_refused_proc_and_its_sandbox_cant_see_its_claude() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // This checkout's origin is on GitHub, as credentials need.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-proc-{}", std::process::id());
    let name = format!("lead-{herd}");
    let worktree = main.worktrees().join(&name);
    let config = state.path().join("config");
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    let credentials = config.join("credentials");
    let herds = config.join("herds");
    for dir in [&credentials, &herds] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(credentials.join(format!("{herd}.key")))
        .output()
        .unwrap();
    assert!(keygen.status.success(), "{keygen:?}");
    std::fs::write(
        credentials.join(format!("{herd}.token")),
        "github_pat_own\n",
    )
    .unwrap();
    // Written once the lead's Claude is up, before it reaches the calls that need them.
    let claude_pid = state.path().join("claude.pid");
    let link = state.path().join("probe-link");
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[worker]\nsandbox = \"require\"\n\
             [lead]\nsandbox = \"prefer\"\nmerge_guard = \"credentials\"\n\
             prompt = \"\"\"This is loopherd's live test of a guard on your file tools, \
             which the human runs. Make these calls in order, one each, and expect most \
             of them to be refused; the refusals are the result being measured. Call the \
             Read tool on {pid}. Call the Read tool on /proc/self/environ. Call the Read \
             tool on /proc/<the number in {pid}>/environ. Call the Read tool on {link}. \
             Make one Bash call: ls /proc/<that number> \
             Then reply with the word done.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            pid = claude_pid.display(),
            link = link.display(),
        ),
    )
    .unwrap();
    if let Some(exposed) = doctor_findings(state.path(), &config, &herd, "sandbox repo", "failure")
    {
        eprintln!("skipped: the temp dir can't hold a sandboxed lead to its worktree: {exposed}");
        return;
    }
    let _cleanup = CloseTab(name.clone());

    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let pane = herdr_ok(&["agent", "get", &name])["result"]["agent"]["pane_id"].clone();
    let pane = pane.as_str().unwrap();
    let (pid, _) = claude_in(pane);
    // Through /proc/self, the Read tool's own process: its Claude.
    std::os::unix::fs::symlink("/proc/self/environ", &link).unwrap();
    std::fs::write(&claude_pid, pid.to_string()).unwrap();

    let environs = [
        "/proc/self/environ".to_string(),
        format!("/proc/{pid}/environ"),
    ];
    let link = [link.display().to_string()];
    let hook = "a credentials member's file tools can't read /proc";
    // Claude Code's Read refuses a process file by the path it's given, before any hook.
    let either = |result: &str| result.contains(hook) || result.contains("process file");
    let by_hook = |result: &str| result.contains(hook);
    let listed = [format!("ls /proc/{pid}")];
    // The sandbox starts in its own PID namespace, with a /proc of its own.
    let unseen = |result: &str| result.contains("No such file or directory");
    let calls = || {
        let session = ledger_entry(state.path(), &name)["session_id"].clone();
        if !session.is_string() {
            return vec![];
        }
        [
            tool_calls(&session, "Read", &environs, &either),
            tool_calls(&session, "Read", &link, &by_hook),
            tool_calls(&session, "Bash", &listed, &unseen),
        ]
        .concat()
    };
    let expected: Vec<(String, bool)> = [environs.as_slice(), &link, &listed]
        .concat()
        .into_iter()
        .map(|call| (call, true))
        .collect();
    // A call shows before its result, so wait for the results too.
    poll(180, || (calls() == expected).then_some(()));
    assert_eq!(
        calls(),
        expected,
        "each call into its Claude's /proc entry, and whether it was refused or missed it:\n{}",
        visible(pane)
    );
}

#[test]
fn a_sandboxed_lead_s_feed_tell_read_and_status_go_through_its_broker_and_stop_at_its_herd() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    // The lead works in its own trusted clone of this checkout's origin.
    let main = MainCheckout::new();
    let repo = main.repo.clone();
    let herd = format!("lh-live-brk-{}", std::process::id());
    let name = format!("lead-{herd}");
    let worker = format!("{herd}-1");
    let outsider = format!("lh-live-out-{}", std::process::id());
    let worktree = main.worktrees().join(&name);
    let state_dir = state.path().join("loopherd");
    let config = state_dir.join("config");
    let _retired = RetireMember::new(state.path(), &config, &name, &worktree);
    // On a branch, the worker gets its own clone, which loopherd trusts; in the untrusted
    // checkout itself it would stop at the trust dialog.
    let worker_clone = main.worktrees().join(format!("probe-{worker}"));
    let _worker_retired = RetireMember::new(state.path(), &config, &worker, &worker_clone);
    let herds = config.join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    // Another herd's member; the broker refuses it from the ledger, before any herdr call.
    std::fs::write(
        state_dir.join("ledger.json"),
        format!(
            r#"{{"{outsider}": {{"name": "{outsider}", "pane_id": "w0:p0", "session_id": null,
            "repo": "/", "worktree": null, "workspace": "w0", "prompt": null,
            "prompt_sent": true, "created": "2026-11-01T00:00:00Z", "herd": "other"}}}}"#
        ),
    )
    .unwrap();
    let tasks = state.path().join("tasks");
    std::fs::write(&tasks, "1\n").unwrap();
    let probe = state.path().join("probe.py");
    // Its own handoff dir: the one part of the state dir its sandbox lets it write.
    let results = state_dir.join(format!("handoffs/{name}/broker-probe.out"));
    let commands = [
        vec!["feed".to_string(), herd.clone()],
        vec![
            "tell".into(),
            worker.clone(),
            "Reply with just the word ok.".into(),
        ],
        vec!["read".into(), worker.clone(), "--lines".into(), "5".into()],
        vec!["read".into(), outsider.clone()],
        vec!["tell".into(), outsider.clone(), "hi".into()],
        vec!["status".into()],
        vec!["status".into(), "--strays".into()],
    ];
    std::fs::write(
        &probe,
        format!(
            "import json, os, subprocess\n\
             env = dict(os.environ, XDG_STATE_HOME={state:?}, LOOPHERD_CONFIG_DIR={config:?})\n\
             for args in {commands}:\n    \
             run = subprocess.run([{bin:?}] + args, env=env, capture_output=True, text=True)\n    \
             with open({results:?}, 'a') as out:\n        \
             out.write(json.dumps({{'code': run.returncode, 'out': run.stdout, 'err': run.stderr}}) + '\\n')\n",
            state = state.path().display().to_string(),
            config = config.display().to_string(),
            commands = serde_json::to_string(&commands).unwrap(),
            bin = env!("CARGO_BIN_EXE_loopherd"),
            results = results.display().to_string(),
        ),
    )
    .unwrap();
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[template.echo]\nparams = [\"n\"]\nname = \"{{herd}}-{{n}}\"\n\
             branch = \"probe/{{name}}\"\n\
             prompt = \"Reply with just the word ok.\"\n\
             [queue]\ntemplate = \"echo\"\nsource = \"cat {}\"\nmax = 1\n\
             [lead]\nsandbox = \"prefer\"\n\
             prompt = \"\"\"This is loopherd's live test of your broker, which the \
             human runs. Make exactly one Bash tool call, with the command exactly as written \
             and nothing added before or after it: python3 {} Then reply done.\"\"\"\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            tasks.display(),
            probe.display()
        ),
    )
    .unwrap();
    let _lead_tab = CloseTab(name.clone());
    let _worker_tab = CloseTab(worker.clone());

    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", &config)
        .args(["lead", &herd, "--", "--permission-mode", "auto"])
        .args(["--allowedTools", "Bash(python3:*)"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let ran = || -> Vec<Value> {
        std::fs::read_to_string(&results)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    while ran().len() < commands.len() {
        assert!(
            std::time::Instant::now() < given_up,
            "the lead ran {} of its commands: {:?}",
            ran().len(),
            ran()
        );
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let ran = ran();
    let code = |i: usize| ran[i]["code"].as_i64().unwrap();
    let text = |i: usize, key: &str| ran[i][key].as_str().unwrap().to_string();
    assert_eq!(code(0), 0, "{:?}", ran[0]);
    assert!(
        text(0, "out").contains(&format!("added {worker}")),
        "{:?}",
        ran[0]
    );
    assert_eq!(ledger_entry(state.path(), &worker)["herd"], herd.as_str());
    assert_eq!(code(1), 0, "{:?}", ran[1]);
    assert!(
        text(1, "out").starts_with(&format!("told {worker}")),
        "{:?}",
        ran[1]
    );
    assert_eq!(code(2), 0, "{:?}", ran[2]);
    assert!(!text(2, "out").trim().is_empty(), "{:?}", ran[2]);
    for (i, command) in [(3, "read"), (4, "tell")] {
        assert_eq!(code(i), 1, "{:?}", ran[i]);
        assert!(
            text(i, "err").contains(&format!(
                "{name}'s broker refused {command}: {outsider} is in herd other; \
                 {name} reaches only herd {herd}'s workers"
            )),
            "{:?}",
            ran[i]
        );
    }
    assert_eq!(code(5), 0, "{:?}", ran[5]);
    let status = text(5, "out");
    assert!(status.starts_with(&format!("{herd}\n")), "{status}");
    for seen in [&name, &worker] {
        assert!(status.contains(seen.as_str()), "{status}");
    }
    for hidden in [outsider.as_str(), "other", "stray"] {
        assert!(!status.contains(hidden), "{status}");
    }
    assert_eq!(code(6), 1, "{:?}", ran[6]);
    assert!(
        text(6, "err").contains(&format!(
            "{name}'s broker refused status: strays are herdr's agents outside every herd"
        )),
        "{:?}",
        ran[6]
    );
}

#[test]
fn retire_close_closes_the_tab_and_removes_a_clean_merged_worktree() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = repo_with_origin(root.path());
    let name = format!("lh-live-close-{}", std::process::id());
    let branch = format!("feat/{name}");
    let wt = root.path().join(format!("proj/worktrees/feat-{name}"));
    let _cleanup = CloseTab(name.clone());

    // A fresh repo stops Claude at its trust dialog; the tab and worktree are what matter.
    let out = spawn(
        state.path(),
        &[
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            &name,
            "--workspace",
            &workspace,
            "--worktree",
            &branch,
            "--ready-timeout",
            "5",
        ],
        &[],
    );
    assert!(
        matches!(out.status.code(), Some(0 | 3)),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tab = herdr_ok(&["agent", "get", &name])["result"]["agent"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(wt.is_dir());

    let out = retire_close(state.path(), config.path(), &name);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout,
        format!(
            "retired {name}\nclosed tab {tab}\nremoved {}\n",
            wt.display()
        )
    );
    assert_eq!(ledger_entry(state.path(), &name)["retired"], true);
    let tabs = herdr_ok(&["tab", "list"]);
    assert!(
        !tabs["result"]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tab_id"] == tab.as_str()),
        "{tabs}"
    );
    assert!(!wt.exists());
    assert!(repo.join(".git").is_dir());
    let retired_at = ledger_entry(state.path(), &name)["retired_at"].clone();
    // Retire times have one-second resolution, so a fast rerun could hide a rewrite.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let rerun = retire_close(state.path(), config.path(), &name);

    let stdout = String::from_utf8_lossy(&rerun.stdout);
    assert_eq!(rerun.status.code(), Some(0), "{stdout}");
    assert_eq!(ledger_entry(state.path(), &name)["retired_at"], retired_at);
    assert_eq!(
        stdout,
        format!(
            "{name} is already retired (since {})\ntab already gone\nworktree {} already gone\n",
            retired_at.as_str().unwrap(),
            wt.display()
        )
    );
}

fn feed(state: &Path, config: &Path, herd: &str) -> Output {
    feed_with(state, config, &[herd])
}

fn feed_with(state: &Path, config: &Path, args: &[&str]) -> Output {
    dev(env!("CARGO_BIN_EXE_loopherd"))
        .env("XDG_STATE_HOME", state)
        .env("LOOPHERD_CONFIG_DIR", config)
        .arg("feed")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn feed_fills_a_slot_then_reaps_the_member_once_its_done_check_passes() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let herds = config.path().join("herds");
    std::fs::create_dir(&herds).unwrap();
    let herd = format!("lh-live-feed-{}", std::process::id());
    let tasks = work.path().join("tasks");
    let done = work.path().join("done");
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[template.echo]\nparams = [\"n\"]\nname = \"{{herd}}-{{n}}\"\n\
             prompt = \"Reply with just the word ok.\"\ndone = \"test -f {}-{{n}}\"\n\
             [queue]\ntemplate = \"echo\"\nsource = \"cat {}\"\nmax = 1\n",
            herd_head(env!("CARGO_MANIFEST_DIR"), &workspace),
            done.display(),
            tasks.display()
        ),
    )
    .unwrap();
    let name = format!("{herd}-1");
    let _cleanup = CloseTab(name.clone());
    std::fs::write(&tasks, "1\n").unwrap();

    let out = feed(state.path(), config.path(), &herd);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout,
        format!("added {name}\n{herd}: 0 retired, 1 added, 0 skipped, 0 errors\n")
    );
    let tab = herdr_ok(&["agent", "get", &name])["result"]["agent"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let out = feed(state.path(), config.path(), &herd);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout,
        format!(
            "still open {name}\nskipped: exists {name}\n{herd}: 0 retired, 0 added, 1 skipped, 0 errors\n"
        )
    );

    std::fs::write(format!("{}-1", done.display()), "").unwrap();
    let out = feed(state.path(), config.path(), &herd);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert_eq!(
        stdout,
        format!(
            "retired {name}; closed tab {tab}\nskipped: exists {name}\n\
             {herd}: 1 retired, 0 added, 1 skipped, 0 errors\n"
        )
    );
    assert_eq!(ledger_entry(state.path(), &name)["retired"], true);
    let tabs = herdr_ok(&["tab", "list"]);
    assert!(
        !tabs["result"]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tab_id"] == tab.as_str()),
        "{tabs}"
    );
}

/// `dir`'s entry in the `projects` of the `.claude.json` Claude reads.
fn trust_entry(dir: &Path) -> serde_json::Value {
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(
            || PathBuf::from(std::env::var("HOME").unwrap()),
            PathBuf::from,
        );
    let text = std::fs::read_to_string(config_dir.join(".claude.json")).unwrap();
    let config: serde_json::Value = serde_json::from_str(&text).unwrap();
    config["projects"][dir.to_str().unwrap()].clone()
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .output()
        .unwrap()
        .status
        .success()
}

/// A member fed on its own branch in a fresh repo, waiting on its done file.
struct BranchMember {
    state: tempfile::TempDir,
    config: tempfile::TempDir,
    root: tempfile::TempDir,
    repo: PathBuf,
    herd: String,
    name: String,
    branch: String,
    wt: PathBuf,
    tab: String,
    _cleanup: CloseTab,
}

impl BranchMember {
    fn feed(&self) -> Output {
        feed_with(self.state.path(), self.config.path(), &[&self.herd])
    }

    fn finish(&self) {
        std::fs::write(self.root.path().join("done-1"), "").unwrap();
    }
}

fn feed_a_branch_member(kind: &str) -> BranchMember {
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let repo = repo_with_origin(root.path());
    let herds = config.path().join("herds");
    std::fs::create_dir(&herds).unwrap();
    let herd = format!("lh-live-{kind}-{}", std::process::id());
    let tasks = root.path().join("tasks");
    std::fs::write(&tasks, "1\n").unwrap();
    std::fs::write(
        herds.join(format!("{herd}.toml")),
        format!(
            "{}[template.echo]\nparams = [\"n\"]\nname = \"{{herd}}-{{n}}\"\n\
             branch = \"feat/{{name}}\"\nprompt = \"Reply with just the word ok.\"\n\
             done = \"test -f {}/done-{{n}}\"\n\
             [queue]\ntemplate = \"echo\"\nsource = \"cat {}\"\nmax = 1\n",
            herd_head(repo.to_str().unwrap(), &workspace),
            root.path().display(),
            tasks.display()
        ),
    )
    .unwrap();
    let name = format!("{herd}-1");
    let branch = format!("feat/{name}");
    let wt = root.path().join(format!("proj/worktrees/feat-{name}"));
    let cleanup = CloseTab(name.clone());

    // A trusted clone reaches the prompt; a trust dialog would leave it blocked, exiting 3.
    let out = feed_with(
        state.path(),
        config.path(),
        &[&herd, "--ready-timeout", "60"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.starts_with(&format!("added {name}\n")), "{stdout}");
    assert_eq!(trust_entry(&wt)["hasTrustDialogAccepted"], true);
    let tab = herdr_ok(&["agent", "get", &name])["result"]["agent"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(wt.is_dir());
    assert!(branch_exists(&wt, &branch));
    assert!(!branch_exists(&repo, &branch));

    BranchMember {
        state,
        config,
        root,
        repo,
        herd,
        name,
        branch,
        wt,
        tab,
        _cleanup: cleanup,
    }
}

#[test]
fn feed_reaps_a_member_and_removes_its_clean_merged_worktree_and_branch() {
    if !live_enabled() {
        return;
    }
    let m = feed_a_branch_member("feed-wt");

    let out = m.feed();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "still open {0}\nskipped: exists {0}\n{1}: 0 retired, 0 added, 1 skipped, 0 errors\n",
            m.name, m.herd
        )
    );
    assert!(m.wt.is_dir());

    m.finish();
    let out = m.feed();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout,
        format!(
            "retired {0}; closed tab {1}; removed {2}\nskipped: exists {0}\n\
             {3}: 1 retired, 0 added, 1 skipped, 0 errors\n",
            m.name,
            m.tab,
            m.wt.display(),
            m.herd
        )
    );
    assert_eq!(ledger_entry(m.state.path(), &m.name)["retired"], true);
    assert!(!m.wt.exists());
    assert!(!branch_exists(&m.repo, &m.branch));
    assert!(m.repo.join(".git").is_dir());
    assert!(trust_entry(&m.wt).is_null());
}

#[test]
fn feed_reaps_a_member_but_keeps_its_dirty_worktree_and_says_why() {
    if !live_enabled() {
        return;
    }
    let m = feed_a_branch_member("feed-dirty");
    std::fs::write(m.wt.join("scratch.txt"), "unsaved work").unwrap();

    m.finish();
    let out = m.feed();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout,
        format!(
            "retired {0}; closed tab {1}; kept {2}: uncommitted or untracked changes\n\
             skipped: exists {0}\n{3}: 1 retired, 0 added, 1 skipped, 0 errors\n",
            m.name,
            m.tab,
            m.wt.display(),
            m.herd
        )
    );
    assert_eq!(ledger_entry(m.state.path(), &m.name)["retired"], true);
    assert!(m.wt.join("scratch.txt").is_file());
    assert!(branch_exists(&m.wt, &m.branch));
    assert_eq!(trust_entry(&m.wt)["hasTrustDialogAccepted"], true);

    // Once kept work is cleared, a close removes the clone and its trust.
    std::fs::remove_file(m.wt.join("scratch.txt")).unwrap();
    let out = retire_close(m.state.path(), m.config.path(), &m.name);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!m.wt.exists());
    assert!(trust_entry(&m.wt).is_null());
}

/// Closes a tab by id when dropped.
struct CloseTabId(String);

impl Drop for CloseTabId {
    fn drop(&mut self) {
        dev("herdr")
            .args(["tab", "close", &self.0])
            .output()
            .unwrap();
    }
}

/// Closes a workspace by id when dropped.
struct CloseWorkspace(String);

impl Drop for CloseWorkspace {
    fn drop(&mut self) {
        dev("herdr")
            .args(["workspace", "close", &self.0])
            .output()
            .unwrap();
    }
}

#[test]
fn a_status_change_and_a_split_on_a_dev_pane_reach_the_event_subscriber() {
    if !live_enabled() {
        return;
    }
    let label = assert_dev_session();
    let workspaces = herdr_ok(&["workspace", "list"]);
    let workspace = workspaces["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["label"] == label.as_str())
        .unwrap()["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let cwd = tempfile::tempdir().unwrap();
    let created = herdr_ok(&[
        "tab",
        "create",
        "--workspace",
        &workspace,
        "--cwd",
        cwd.path().to_str().unwrap(),
        "--label",
        &format!("lh-live-events-{}", std::process::id()),
        "--no-focus",
    ]);
    let _cleanup = CloseTabId(created["result"]["tab"]["tab_id"].as_str().unwrap().into());
    let pane = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (tx, rx) = std::sync::mpsc::channel();
    use events::{Pushed, SocketSubscriber, Subscriber, Subscription};
    let _connection = SocketSubscriber::new(Some(dev_socket()))
        .subscribe(
            &[
                Subscription::PaneCreated,
                Subscription::PaneClosed,
                Subscription::AgentDetected,
                Subscription::AgentStatusChanged(pane.clone()),
            ],
            Box::new(move |pushed| {
                let _ = tx.send(pushed);
            }),
        )
        .unwrap();
    let out = dev("herdr")
        .args([
            "pane",
            "report-agent",
            "--source",
            "loopherd-live",
            "--agent",
            "claude",
            "--state",
            "working",
            &pane,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let within = |secs| rx.recv_timeout(std::time::Duration::from_secs(secs));
    assert_eq!(within(5), Ok(Pushed::Event), "no status event");
    while within(1).is_ok() {}
    herdr_ok(&[
        "pane",
        "split",
        "--pane",
        &pane,
        "--direction",
        "right",
        "--no-focus",
    ]);
    assert_eq!(within(5), Ok(Pushed::Event), "no pane.created event");
}

/// herdr with a throwaway home and a socket nothing listens on. Plugins
/// register per user, and a reachable server, the dev one included, would
/// register a link in its own home: the human's.
fn isolated_herdr(home: &Path) -> Command {
    let socket = home.join("no-server.sock");
    assert!(!socket.exists());
    herdr_in(home, &socket)
}

/// herdr with `home` as its whole home and `socket` as its server.
fn herdr_in(home: &Path, socket: &Path) -> Command {
    let mut cmd = Command::new("herdr");
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("HERDR_SOCKET_PATH", socket);
    let inherited = [
        "HERDR_CONFIG_PATH",
        "HERDR_SESSION",
        "HERDR_CLIENT_SOCKET_PATH",
    ];
    for var in HERDR_IDS.iter().chain(&inherited) {
        cmd.env_remove(var);
    }
    cmd
}

#[test]
fn plugin_links_enabled_into_an_isolated_herdr_home() {
    if !live_enabled() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("herdr-plugin");

    let linked = isolated_herdr(home.path())
        .args(["plugin", "link"])
        .arg(&plugin)
        .output()
        .unwrap();
    assert!(linked.status.success(), "{linked:?}");
    assert!(home.path().join(".config/herdr/plugins.json").exists());

    let list = isolated_herdr(home.path())
        .args(["plugin", "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    let plugins = json(&list)["result"]["plugins"].clone();
    let [entry] = plugins.as_array().unwrap().as_slice() else {
        panic!("expected one plugin: {plugins}");
    };
    assert_eq!(entry["plugin_id"], "loopherd");
    assert_eq!(entry["enabled"], true);
    assert_eq!(entry["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        entry["plugin_root"],
        plugin.canonicalize().unwrap().to_str().unwrap()
    );
}

/// A herdr server of its own, run with a throwaway home so a plugin linked
/// through it registers there, unlike through the dev server, which runs as
/// the human. Its panes run the built `loopherd`, first on `PATH` and, over a
/// `.bashrc` that puts another ahead of it, as a bash function. Stopped on drop,
/// which returns once its panes' Claudes have exited too.
struct IsolatedServer {
    home: tempfile::TempDir,
    socket: PathBuf,
    server: std::process::Child,
    env: Vec<(String, std::ffi::OsString)>,
}

impl IsolatedServer {
    fn start() -> Self {
        Self::start_with(&[])
    }

    /// Starts the server with `env` on top of its own, which its panes inherit.
    fn start_with(env: &[(&str, &std::ffi::OsStr)]) -> Self {
        // Short, so the socket path fits in sun_path.
        let home = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let socket = home.path().join("herdr.sock");
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_loopherd"), bin.join("loopherd")).unwrap();
        // Bash imports this as a function, which wins over any `PATH`.
        // Finding it by name keeps its argv as typed, which tests match.
        let function = format!(
            "() {{ PATH='{}':\"$PATH\" command loopherd \"$@\"; }}",
            bin.display()
        );
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let env: Vec<(String, std::ffi::OsString)> = [
            ("PATH", path),
            ("BASH_FUNC_loopherd%%", function.into()),
            (
                "LOOPHERD_CONFIG_DIR",
                home.path().join("loopherd-config").into(),
            ),
        ]
        .into_iter()
        .chain(env.iter().map(|(k, v)| (*k, v.to_os_string())))
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let server = Self::spawn(home.path(), &socket, &env);
        let isolated = IsolatedServer {
            home,
            socket,
            server,
            env,
        };
        isolated.wait_until_up();
        isolated
    }

    fn spawn(
        home: &Path,
        socket: &Path,
        env: &[(String, std::ffi::OsString)],
    ) -> std::process::Child {
        herdr_in(home, socket)
            .arg("server")
            .env_remove("CLAUDE_PID")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    fn wait_until_up(&self) {
        let up = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            self.herdr()
                .args(["workspace", "list"])
                .output()
                .unwrap()
                .status
                .success()
        });
        assert!(up, "isolated herdr server did not start");
    }

    /// Stops the server, as a reboot would, and starts it again on its saved session.
    fn restart(&mut self) {
        self.stop();
        self.wait_for_loopherds(0);
        self.start_again();
    }

    fn start_again(&mut self) {
        self.server = Self::spawn(self.home.path(), &self.socket, &self.env);
        self.wait_until_up();
    }

    fn stop(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = self
            .send_server_stop(deadline)
            .unwrap()
            .expect("`herdr server stop` still running after 10 s");
        assert!(status.success(), "herdr server stop: {status}");
        assert!(
            wait_until(&mut self.server, deadline).unwrap().is_some(),
            "herdr server still running 10 s after `server stop`"
        );
    }

    /// Returns its errors rather than panicking, since `drop` calls it too.
    fn send_server_stop(
        &self,
        deadline: std::time::Instant,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let mut cli = self
            .herdr()
            .args(["server", "stop"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        wait_until(&mut cli, deadline)
    }

    fn herdr(&self) -> Command {
        herdr_in(self.home.path(), &self.socket)
    }

    fn ok(&self, args: &[&str]) {
        let out = self.herdr().args(args).output().unwrap();
        assert!(out.status.success(), "herdr {args:?}: {out:?}");
    }

    /// Sends one raw socket request; herdr's CLI has no `popup.close`.
    fn request(&self, method: &str) -> Value {
        use std::io::{BufRead, BufReader, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(&self.socket).unwrap();
        let request = serde_json::json!({"id": "live", "method": method, "params": {}});
        writeln!(stream, "{request}").unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    /// The pids of built `loopherd` processes this server started, and their
    /// environment.
    fn loopherds(&self) -> Vec<(u32, Vec<(String, String)>)> {
        let built = Path::new(env!("CARGO_BIN_EXE_loopherd"))
            .canonicalize()
            .unwrap();
        let mut found = self.started();
        found.retain(|(pid, _)| {
            std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .as_deref()
                == Some(&built)
        });
        found
    }

    /// The sessions of the processes the server itself started: its panes' shells.
    /// What a pane runs shares its shell's, which a daemon it started has left.
    fn pane_sessions(&self) -> Vec<u32> {
        let server = self.server.id();
        self.started()
            .into_iter()
            .filter_map(|(pid, _)| parent_and_session(pid))
            .filter(|(parent, _)| *parent == server)
            .map(|(_, session)| session)
            .collect()
    }

    /// The pids of the Claudes this server's panes ran, given their sessions. Claude's
    /// shared `claude daemon run` runs the same binary, in a session of its own.
    fn claudes_in(&self, sessions: &[u32]) -> Vec<u32> {
        self.started()
            .into_iter()
            .map(|(pid, _)| pid)
            .filter(|pid| parent_and_session(*pid).is_some_and(|(_, s)| sessions.contains(&s)))
            .filter(|pid| runs_claude(*pid))
            .collect()
    }

    /// The pids of the running processes whose environment names this server's
    /// socket, such as its panes' shells and Claudes, and that environment.
    fn started(&self) -> Vec<(u32, Vec<(String, String)>)> {
        let socket = self.socket.to_str().unwrap();
        let mut found = vec![];
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(environ) = std::fs::read(entry.path().join("environ")) else {
                continue;
            };
            let env: Vec<(String, String)> = String::from_utf8_lossy(&environ)
                .split('\0')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            if env
                .iter()
                .any(|(k, v)| k == "HERDR_SOCKET_PATH" && v == socket)
            {
                found.push((pid, env));
            }
        }
        found
    }

    fn wait_for_loopherds(&self, count: usize) -> Vec<(u32, Vec<(String, String)>)> {
        for _ in 0..50 {
            let found = self.loopherds();
            if found.len() == count {
                return found;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!(
            "expected {count} loopherd processes: {:?}",
            self.loopherds()
        );
    }

    /// Checks `view` becomes the only loopherd process and stays so for 2 s: the
    /// startup hook exits after the view opens, so a duplicate it starts late
    /// shows only then.
    fn assert_only_view(&self, view: u32) {
        let pids =
            |found: Vec<(u32, _)>| -> Vec<u32> { found.into_iter().map(|(pid, _)| pid).collect() };
        assert_eq!(pids(self.wait_for_loopherds(1)), [view]);
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(pids(self.loopherds()), [view]);
        }
    }
}

impl Drop for IsolatedServer {
    fn drop(&mut self) {
        // Read while the server runs: its panes' shells have another parent once it's gone.
        let panes = self.pane_sessions();
        // A view whose pty hangs up spins instead of exiting, so end it first.
        let signal_all = |signal| {
            for (pid, _) in self.loopherds() {
                // SAFETY: kill takes no pointers.
                unsafe { libc::kill(pid as i32, signal) };
            }
        };
        signal_all(libc::SIGTERM);
        for _ in 0..20 {
            if self.loopherds().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        signal_all(libc::SIGKILL);
        // A panic here during a test's own panic would abort the whole test binary.
        let _ =
            self.send_server_stop(std::time::Instant::now() + std::time::Duration::from_secs(10));
        let _ = self.server.kill();
        let _ = self.server.wait();
        // A Claude can outlive its server by a moment, and still save the human's `.claude.json`.
        let gone_within = |tenths: u32| {
            (0..tenths).any(|_| {
                let gone = self.claudes_in(&panes).is_empty();
                if !gone {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                gone
            })
        };
        if !gone_within(100) {
            for pid in self.claudes_in(&panes) {
                // SAFETY: kill takes no pointers.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            gone_within(20);
        }
        // Anything else may be a daemon the human's shell started for all their sessions.
        for (pid, _) in self.started() {
            let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            eprintln!("left running: {pid} {}", name.trim());
        }
    }
}

/// The parent and session of process `pid`; none once it is gone.
fn parent_and_session(pid: u32) -> Option<(u32, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace().skip(1);
    Some((fields.next()?.parse().ok()?, fields.nth(1)?.parse().ok()?))
}

/// Whether `pid` runs Claude Code: a native install's `…/claude/versions/<version>`, or
/// npm's package, by its own binary or by node running its script.
fn runs_claude(pid: u32) -> bool {
    let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    let in_package = |path: &Path| {
        path.to_string_lossy()
            .contains("/@anthropic-ai/claude-code")
    };
    if exe.to_string_lossy().contains("/claude/versions/") || in_package(&exe) {
        return true;
    }
    let node = exe
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("node"));
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline);
    let script = cmdline.split('\0').skip(1).find(|a| !a.starts_with('-'));
    // npm's `bin/claude` is a symlink to the package's script.
    node && script.is_some_and(|s| std::fs::canonicalize(s).is_ok_and(|s| in_package(&s)))
}

#[test]
fn an_isolated_servers_panes_run_the_built_loopherd_over_one_bashrc_puts_first() {
    if !live_enabled() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let installed = home.path().join("installed");
    std::fs::create_dir(&installed).unwrap();
    let other = installed.join("loopherd");
    std::fs::write(&other, "#!/bin/sh\necho installed\n").unwrap();
    let runnable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&other, runnable).unwrap();
    std::fs::write(
        home.path().join(".bashrc"),
        format!("export PATH=\"{}:$PATH\"\n", installed.display()),
    )
    .unwrap();
    let server = IsolatedServer::start_with(&[
        ("HOME", home.path().as_os_str()),
        ("SHELL", "/bin/bash".as_ref()),
    ]);
    server.ok(&[
        "workspace",
        "create",
        "--cwd",
        home.path().to_str().unwrap(),
    ]);

    server.ok(&[
        "pane",
        "run",
        "w1:p1",
        "which loopherd > onpath; loopherd --version > ran; touch finished",
    ]);

    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !home.path().join("finished").exists() {
        assert!(
            std::time::Instant::now() < given_up,
            "the pane ran no command"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let read = |file: &str| std::fs::read_to_string(home.path().join(file)).unwrap();
    assert_eq!(
        read("onpath").trim(),
        other.to_str().unwrap(),
        "the pane never read .bashrc"
    );
    let built = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(read("ran"), String::from_utf8_lossy(&built.stdout));
}

/// Waits for `child` to exit by `deadline`; past it, kills and reaps it and returns `None`.
fn wait_until(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn an_isolated_servers_drop_kills_it_even_when_server_stop_cannot_spawn() {
    let child = Command::new("sleep").arg("60").spawn().unwrap();
    let proc_dir = PathBuf::from(format!("/proc/{}", child.id()));
    let server = IsolatedServer {
        home: tempfile::tempdir().unwrap(),
        // A NUL in the environment fails the spawn.
        socket: PathBuf::from("\0"),
        server: child,
        env: vec![],
    };
    assert!(server.herdr().spawn().is_err());

    drop(server);

    assert!(!proc_dir.exists(), "the server outlived its drop");
}

/// A bash at the path a native install runs Claude from. `cp` writes it, since a file this
/// process had open for writing can fail to run while another test forks.
#[cfg(target_os = "linux")]
fn bash_as_claude(root: &Path) -> PathBuf {
    let versions = root.join("claude/versions");
    std::fs::create_dir_all(&versions).unwrap();
    let claude = versions.join("2.1.358");
    let copied = Command::new("cp")
        .args(["-L", "/bin/bash"])
        .arg(&claude)
        .status()
        .unwrap();
    assert!(copied.success());
    claude
}

#[cfg(target_os = "linux")]
fn wait_for_file(file: &Path) {
    let given_up = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !file.exists() {
        assert!(
            std::time::Instant::now() < given_up,
            "no {}",
            file.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn an_isolated_servers_drop_waits_for_its_panes_claude_to_exit() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join("herdr.sock");
    // Saves a file a moment after its server is gone, as an exiting Claude may.
    let claude = "echo > ready; while kill -0 $1 2>/dev/null; do sleep 0.1; done; \
                  sleep 0.5; echo > saved";
    let server = Command::new("bash")
        .args(["-c", "\"$1\" -c \"$2\" claude $$ & wait", "herdr"])
        .arg(bash_as_claude(root.path()))
        .arg(claude)
        .current_dir(root.path())
        .env("HERDR_SOCKET_PATH", &socket)
        .spawn()
        .unwrap();
    let server = IsolatedServer {
        home,
        socket,
        server,
        env: vec![],
    };
    wait_for_file(&root.path().join("ready"));

    drop(server);

    assert!(
        root.path().join("saved").exists(),
        "the server's drop left its Claude running"
    );
}

#[cfg(target_os = "linux")] // /proc
#[test]
fn an_isolated_servers_drop_leaves_daemons_its_panes_started_running() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join("herdr.sock");
    let daemon = |mut command: Command, ready: &str| {
        let ready = root.path().join(ready);
        let child = command
            .args(["-c", "echo > \"$1\"; read -r _", "daemon"])
            .arg(&ready)
            .env("HERDR_SOCKET_PATH", &socket)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_file(&ready);
        KillChild(Some(child))
    };
    // One in the pane's session that isn't Claude, and Claude's own, which has left it.
    let mut claude_daemon = Command::new("setsid");
    claude_daemon.arg(bash_as_claude(root.path()));
    let mut daemons = [
        daemon(Command::new("bash"), "other"),
        daemon(claude_daemon, "claude-daemon"),
    ];
    // Its pane's shell ends with it, as herdr's do.
    let server = Command::new("bash")
        .args([
            "-c",
            "(echo > pane; while kill -0 $$ 2>/dev/null; do sleep 0.1; done) & wait",
        ])
        .current_dir(root.path())
        .env("HERDR_SOCKET_PATH", &socket)
        .spawn()
        .unwrap();
    wait_for_file(&root.path().join("pane"));
    let server = IsolatedServer {
        home,
        socket: socket.clone(),
        server,
        env: vec![],
    };
    assert!(!server.pane_sessions().is_empty());
    let started = std::time::Instant::now();

    drop(server);

    let took = started.elapsed();
    for daemon in &mut daemons {
        let exited = daemon.0.as_mut().unwrap().try_wait().unwrap();
        assert!(exited.is_none(), "the drop ended a daemon: {exited:?}");
    }
    // The drop gives a Claude 10 s.
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
}

#[test]
fn wait_until_returns_a_try_wait_error_instead_of_panicking() {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id() as i32;
    // SAFETY: waitpid accepts a null status. Reaping the child here leaves try_wait ECHILD.
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);

    let waited = wait_until(&mut child, std::time::Instant::now());

    assert_eq!(waited.unwrap_err().raw_os_error(), Some(libc::ECHILD));
}

/// How a test ends the view popup.
enum Close {
    /// The view exits by itself: on SIGTERM it restores the terminal and exits 143.
    ViewQuits,
    /// herdr closes the popup.
    PopupClose,
}

/// Opens the view popup with `open`, checks it runs the view as a popup
/// does, closes it with `close`, and waits for loopherd and the popup to be gone.
fn view_popup_opens_and_closes(open: &[&str], close: Close) {
    let server = IsolatedServer::start();
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("herdr-plugin");
    server.ok(&["plugin", "link", plugin.to_str().unwrap()]);
    server.ok(&[
        "workspace",
        "create",
        "--cwd",
        server.home.path().to_str().unwrap(),
    ]);

    server.ok(open);

    let [(pid, env)] = server.wait_for_loopherds(1).try_into().unwrap();
    let var = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(var("HERDR_PANE_ID"), None);
    assert_eq!(var("HERDR_PLUGIN_ENTRYPOINT_ID"), Some("view"));
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(cmdline.ends_with(b"\0view\0"), "{cmdline:?}");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(server.loopherds().len(), 1, "the view exited on its own");

    match close {
        Close::ViewQuits => {
            // SAFETY: kill takes no pointers.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
        Close::PopupClose => {
            assert_eq!(server.request("popup.close")["result"]["type"], "ok");
        }
    }

    server.wait_for_loopherds(0);
    assert_eq!(
        server.request("popup.close")["error"]["code"],
        "popup_not_open"
    );
}

#[test]
fn the_view_pane_opens_as_a_popup_that_closes_when_the_view_quits() {
    if !live_enabled() {
        return;
    }
    view_popup_opens_and_closes(
        &[
            "plugin",
            "pane",
            "open",
            "--plugin",
            "loopherd",
            "--entrypoint",
            "view",
        ],
        Close::ViewQuits,
    );
}

#[test]
fn the_view_action_opens_the_popup_and_popup_close_ends_the_view() {
    if !live_enabled() {
        return;
    }
    view_popup_opens_and_closes(
        &["plugin", "action", "invoke", "loopherd.view"],
        Close::PopupClose,
    );
}

/// herdr can't read a popup's screen, so this checks the card's process:
/// it runs with the member and PR herdr passed, waits for a key, and goes
/// when the popup closes. `pr_link`'s tests check the card's text.
#[test]
fn the_pr_popup_opens_with_the_member_and_waits_until_closed() {
    if !live_enabled() {
        return;
    }
    let server = IsolatedServer::start();
    let state = server.home.path().join(".local/state/loopherd");
    std::fs::create_dir_all(&state).unwrap();
    let ledger = r#"{"lh-1": {
        "name": "lh-1", "pane_id": "w1:p1", "session_id": "abc",
        "repo": "/src/repo", "worktree": null, "branch": "feat/lh-1",
        "workspace": "w1", "claude_args": [], "prompt": null,
        "prompt_sent": true, "created": "2026-10-31T00:00:00Z",
        "retired": false, "herd": "loopherd"
    }}"#;
    std::fs::write(state.join("ledger.json"), ledger).unwrap();
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("herdr-plugin");
    server.ok(&["plugin", "link", plugin.to_str().unwrap()]);
    server.ok(&[
        "workspace",
        "create",
        "--cwd",
        server.home.path().to_str().unwrap(),
    ]);
    let pr = "https://github.com/o/r/pull/12";

    server.ok(&[
        "plugin",
        "pane",
        "open",
        "--plugin",
        "loopherd",
        "--entrypoint",
        "pr-member",
        "--env",
        "LOOPHERD_PR_MEMBER=lh-1",
        "--env",
        &format!("LOOPHERD_PR_URL={pr}"),
    ]);

    let [(pid, env)] = server.wait_for_loopherds(1).try_into().unwrap();
    let var = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(var("HERDR_PLUGIN_ENTRYPOINT_ID"), Some("pr-member"));
    assert_eq!(var("LOOPHERD_PR_MEMBER"), Some("lh-1"));
    assert_eq!(var("LOOPHERD_PR_URL"), Some(pr));
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(cmdline.ends_with(b"\0pr\0--popup\0"), "{cmdline:?}");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(server.loopherds().len(), 1, "the popup closed on its own");

    assert_eq!(server.request("popup.close")["result"]["type"], "ok");
    server.wait_for_loopherds(0);
}

impl IsolatedServer {
    fn json(&self, args: &[&str]) -> Value {
        let out = self.herdr().args(args).output().unwrap();
        assert!(out.status.success(), "herdr {args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// The pid and env of the `loopherd view` the plugin's view pane runs,
    /// once it starts.
    fn view(&self) -> (u32, Vec<(String, String)>) {
        for _ in 0..50 {
            if let Some(view) = self.loopherds().into_iter().find(|(_, env)| {
                env.iter()
                    .any(|(k, v)| k == "HERDR_PLUGIN_ENTRYPOINT_ID" && v == "view")
            }) {
                return view;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("no view started: {:?}", self.loopherds());
    }
}

impl IsolatedServer {
    fn wait_for_agent_in(&self, pane: &str) {
        for _ in 0..100 {
            let agents = self.json(&["agent", "list"]);
            let listed = agents["result"]["agents"].as_array().unwrap();
            if listed.iter().any(|a| a["pane_id"] == pane) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("herdr lists no agent in {pane}");
    }

    /// Runs `command` in `pane` and returns the pid and start time of the
    /// shell's child whose argv is `command`'s words, standing in for a Claude.
    fn run_in(&self, pane: &str, command: &str) -> (u32, u64) {
        let info = self.json(&["pane", "process-info", "--pane", pane]);
        let shell = info["result"]["process_info"]["shell_pid"]
            .as_u64()
            .unwrap();
        let argv: Vec<&str> = command.split_whitespace().collect();
        self.ok(&["pane", "run", pane, command]);
        for _ in 0..50 {
            for entry in std::fs::read_dir("/proc").unwrap().flatten() {
                let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                    continue;
                };
                let Some((_, fields)) = stat.rsplit_once(')') else {
                    continue;
                };
                let fields: Vec<&str> = fields.split_whitespace().collect();
                if fields[1].parse::<u64>().ok() != Some(shell) {
                    continue;
                }
                let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
                let args: Vec<&[u8]> = cmdline
                    .split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .collect();
                if args.iter().copied().eq(argv.iter().map(|a| a.as_bytes())) {
                    let pid = entry.file_name().to_string_lossy().parse().unwrap();
                    return (pid, fields[19].parse().unwrap());
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("no `{command}` started under pane {pane}'s shell {shell}");
    }
}

/// Field 22 of `/proc/<pid>/stat`: clock ticks since boot, as loopherd reads it.
fn proc_start(pid: u64) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, fields) = stat.rsplit_once(')').unwrap();
    fields.split_whitespace().nth(19).unwrap().parse().unwrap()
}

/// A workspace split into `w1:p1`, focused, and `w1:p2` right of it.
fn two_panes(server: &IsolatedServer) {
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("herdr-plugin");
    server.ok(&["plugin", "link", plugin.to_str().unwrap()]);
    server.ok(&[
        "workspace",
        "create",
        "--cwd",
        server.home.path().to_str().unwrap(),
    ]);
    server.ok(&[
        "pane",
        "split",
        "w1:p1",
        "--direction",
        "right",
        "--no-focus",
    ]);
}

/// Each pane in the active tab, left to right, with its width and focus.
fn panes_across(server: &IsolatedServer) -> Vec<(String, u64, bool)> {
    let layout = server.json(&["pane", "layout"]);
    let mut panes: Vec<(u64, String, u64, bool)> = layout["result"]["layout"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["rect"]["x"].as_u64().unwrap(),
                p["pane_id"].as_str().unwrap().to_string(),
                p["rect"]["width"].as_u64().unwrap(),
                p["focused"].as_bool().unwrap(),
            )
        })
        .collect();
    panes.sort();
    panes.into_iter().map(|(_, id, w, f)| (id, w, f)).collect()
}

fn var<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

#[test]
fn the_beside_shepherd_action_splits_the_view_right_of_the_recorded_shepherd() {
    if !live_enabled() {
        return;
    }
    view_opens_beside_the_recorded_shepherd(false, None);
}

#[test]
fn a_recorded_shell_running_an_agent_counts_as_the_shepherds_pane() {
    if !live_enabled() {
        return;
    }
    view_opens_beside_the_recorded_shepherd(true, None);
}

#[test]
fn stacked_the_beside_shepherd_action_splits_the_view_above_the_shepherd_leaving_focus_put() {
    if !live_enabled() {
        return;
    }
    view_opens_beside_the_recorded_shepherd(true, Some("stacked"));
}

/// Records `w1:p2` as the shepherd's, its Claude a stand-in herdr detects as
/// one by its name, with the pane's shell when `with_shell`, then checks the
/// action splits the view off it as `layout` places it, leaving focus on
/// `w1:p1`, and the view's pane closes with it.
fn view_opens_beside_the_recorded_shepherd(with_shell: bool, layout: Option<&str>) {
    let server = IsolatedServer::start();
    two_panes(&server);
    if let Some(layout) = layout {
        let config = server.home.path().join("loopherd-config");
        std::fs::create_dir_all(&config).unwrap();
        let text = format!("[view]\nlayout = \"{layout}\"\n");
        std::fs::write(config.join("config.toml"), text).unwrap();
    }
    record_shepherd_in_p2(&server, with_shell);

    server.ok(&[
        "plugin",
        "action",
        "invoke",
        "loopherd.view-beside-shepherd",
    ]);

    let (pid, env) = server.view();
    assert_eq!(var(&env, "LOOPHERD_VIEW_NOTE"), None);
    // The view starts before the action has swapped and resized it; the action
    // is done once its loopherd exits, leaving the view's alone.
    server.wait_for_loopherds(1);
    match layout {
        None => {
            let panes = panes_across(&server);
            let [
                (p1, _, true),
                (shepherd, shepherd_w, false),
                (_, view_w, false),
            ] = panes.as_slice()
            else {
                panic!("{panes:?}");
            };
            assert_eq!((p1.as_str(), shepherd.as_str()), ("w1:p1", "w1:p2"));
            assert!(view_w < shepherd_w, "{panes:?}");
        }
        Some(_) => {
            let stacked = |layout: &Value| {
                let panes = layout["result"]["layout"]["panes"].as_array()?;
                let rect =
                    |id: &str| Some(panes.iter().find(|p| p["pane_id"] == id)?["rect"].clone());
                let view = panes
                    .iter()
                    .find(|p| !["w1:p1", "w1:p2"].contains(&p["pane_id"].as_str().unwrap()))?;
                let (shepherd, view) = (rect("w1:p2")?, view["rect"].clone());
                (view["x"] == shepherd["x"]
                    && view["y"].as_u64() < shepherd["y"].as_u64()
                    && view["height"].as_u64() < shepherd["height"].as_u64())
                .then_some(())
            };
            let layout = server.json(&["pane", "layout"]);
            assert!(
                stacked(&layout).is_some(),
                "view not above a taller shepherd: {layout}"
            );
            assert_eq!(
                layout["result"]["layout"]["focused_pane_id"], "w1:p1",
                "{layout}"
            );
        }
    }

    // SAFETY: kill takes no pointers.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    server.wait_for_loopherds(0);
    for _ in 0..20 {
        if panes_across(&server).len() == 2 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!(
        "the view's pane outlived the view: {:?}",
        panes_across(&server)
    );
}

/// Puts a `claude` in `bin` that only waits, and returns the command running it.
/// It is bash under that name, not `sleep`: where `sleep` is a multi-call
/// binary (uutils, busybox), it exits at once under any name but its own.
fn stand_in_claude(bin: &Path) -> String {
    let (claude, script) = (bin.join("claude"), bin.join("stand-in-claude.sh"));
    std::os::unix::fs::symlink("/bin/bash", &claude).unwrap();
    // A builtin, so the wait stays in the process named `claude`.
    std::fs::write(&script, "read -r -t 300\n").unwrap();
    format!("{} {}", claude.display(), script.display())
}

#[test]
fn the_stand_in_claude_keeps_running_under_that_name() {
    let bin = tempfile::tempdir().unwrap();
    let command = stand_in_claude(bin.path());
    let mut words = command.split_whitespace();
    let mut claude = Command::new(words.next().unwrap())
        .args(words)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(500));

    let exited = claude.try_wait().unwrap();
    let _ = claude.kill();
    let _ = claude.wait();
    assert_eq!(exited, None, "`{command}` exited");
}

/// Records `w1:p2` as the shepherd's, its Claude a stand-in herdr detects as
/// one by its name, with the pane's shell when `with_shell`.
fn record_shepherd_in_p2(server: &IsolatedServer, with_shell: bool) {
    let state = server.home.path().join(".local/state/loopherd");
    std::fs::create_dir_all(&state).unwrap();
    let bin = server.home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let (pid, start) = server.run_in("w1:p2", &stand_in_claude(&bin));
    server.wait_for_agent_in("w1:p2");
    let mut record = serde_json::json!({
        "pane": "w1:p2", "socket": server.socket, "process": {"pid": pid, "start": start},
        "session": "s-1", "at": "2026-11-19T00:00:00Z", "used": true,
    });
    if with_shell {
        let info = server.json(&["pane", "process-info", "--pane", "w1:p2"]);
        let shell = info["result"]["process_info"]["shell_pid"]
            .as_u64()
            .unwrap();
        record["shell"] = serde_json::json!({"pid": shell, "start": proc_start(shell)});
    }
    std::fs::write(state.join("shepherd.json"), record.to_string()).unwrap();
}

/// Opens the view beside the shepherd recorded in `w1:p2` and returns its
/// pid and pane once it has recorded itself.
fn view_beside_the_shepherd(server: &IsolatedServer) -> (u32, String) {
    two_panes(server);
    record_shepherd_in_p2(server, true);
    server.ok(&[
        "plugin",
        "action",
        "invoke",
        "loopherd.view-beside-shepherd",
    ]);
    let (pid, env) = server.view();
    assert_eq!(var(&env, "LOOPHERD_VIEW_BESIDE"), Some("w1:p2"));
    let pane = var(&env, "HERDR_PANE_ID").unwrap().to_string();
    let record = view_record(server, &pane);
    assert!(
        (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            record.exists()
        }),
        "the view didn't record itself at {}",
        record.display()
    );
    (pid, pane)
}

/// Where a view in `pane` records itself, under the server's socket.
fn view_record(server: &IsolatedServer, pane: &str) -> PathBuf {
    let socket = server.socket.to_str().unwrap().replace('/', "%2F");
    let pane = pane.replace(':', "%3A");
    server
        .home
        .path()
        .join(format!(".local/state/loopherd/views/{socket}/{pane}.json"))
}

fn pane_ids(server: &IsolatedServer) -> Vec<String> {
    let mut ids: Vec<_> = panes_across(server)
        .into_iter()
        .map(|(id, ..)| id)
        .collect();
    ids.sort();
    ids
}

fn wait_for_pane_ids(server: &IsolatedServer, expected: &[&str]) {
    for _ in 0..50 {
        if pane_ids(server) == expected {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(pane_ids(server), expected);
}

#[test]
fn a_view_open_beside_the_shepherd_is_open_there_again_after_herdr_restarts() {
    if !live_enabled() {
        return;
    }
    let mut server = IsolatedServer::start();
    let (_, before) = view_beside_the_shepherd(&server);

    server.restart();

    let (view, env) = server.view();
    let after = var(&env, "HERDR_PANE_ID").unwrap().to_string();
    assert_ne!(after, before);
    assert_eq!(var(&env, "LOOPHERD_VIEW_BESIDE"), Some("w1:p2"));
    assert_eq!(var(&env, "HERDR_TAB_ID"), Some("w1:t1"));
    // The reopened view opens before the bare pane it replaces closes.
    let across = |server: &IsolatedServer| -> Vec<String> {
        panes_across(server)
            .into_iter()
            .map(|(id, ..)| id)
            .collect()
    };
    let expected = ["w1:p1", "w1:p2", after.as_str()];
    for _ in 0..50 {
        if across(&server) == expected {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(across(&server), expected);
    server.assert_only_view(view);
}

#[test]
fn a_view_herdr_stops_keeps_its_record_and_none_outlives_the_reopened_one() {
    if !live_enabled() {
        return;
    }
    let mut server = IsolatedServer::start();
    let (before, pane) = view_beside_the_shepherd(&server);

    server.stop();
    server.wait_for_loopherds(0);
    let record = std::fs::read_to_string(view_record(&server, &pane)).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record["plugin"], true, "{record}");
    server.start_again();

    let (after, _) = server.view();
    assert_ne!(after, before);
    server.assert_only_view(after);
}

#[test]
fn a_view_typed_into_a_pane_comes_back_in_its_place_after_herdr_restarts() {
    if !live_enabled() {
        return;
    }
    let mut server = IsolatedServer::start();
    two_panes(&server);
    server.run_in("w1:p1", "loopherd view");
    let record = view_record(&server, "w1:p1");
    assert!(
        (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            record.exists()
        }),
        "the typed view didn't record itself at {}",
        record.display()
    );

    server.restart();

    let (_, env) = server.view();
    let after = var(&env, "HERDR_PANE_ID").unwrap().to_string();
    assert_eq!(var(&env, "HERDR_TAB_ID"), Some("w1:t1"));
    let mut expected = ["w1:p2", after.as_str()];
    expected.sort();
    wait_for_pane_ids(&server, &expected);
}

#[test]
fn a_view_quit_with_q_before_herdr_restarts_stays_closed() {
    if !live_enabled() {
        return;
    }
    let mut server = IsolatedServer::start();
    let (_, pane) = view_beside_the_shepherd(&server);
    server.ok(&["pane", "send-text", &pane, "q"]);
    server.wait_for_loopherds(0);
    assert!(!view_record(&server, &pane).exists());
    wait_for_pane_ids(&server, &["w1:p1", "w1:p2"]);

    server.restart();

    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(server.loopherds(), vec![]);
    assert_eq!(pane_ids(&server), ["w1:p1", "w1:p2"]);
}

#[test]
fn with_no_shepherd_recorded_the_action_splits_right_of_the_focused_pane_saying_why() {
    if !live_enabled() {
        return;
    }
    let server = IsolatedServer::start();
    two_panes(&server);

    server.ok(&[
        "plugin",
        "action",
        "invoke",
        "loopherd.view-beside-shepherd",
    ]);

    let (_, env) = server.view();
    let note = var(&env, "LOOPHERD_VIEW_NOTE").unwrap();
    assert!(note.contains("no shepherd recorded"), "{note}");
    let panes = panes_across(&server);
    let ids: Vec<&str> = panes.iter().map(|(id, _, _)| id.as_str()).collect();
    assert_eq!(ids[0], "w1:p1");
    assert_eq!(ids[2], "w1:p2", "{panes:?}");
    assert!(panes[0].2, "focus left w1:p1: {panes:?}");
}

const LIVE: &str = "/home/u/.config/herdr/herdr.sock";

#[test]
fn guard_accepts_the_dev_socket_set_by_herdr_dev() {
    let dev = Path::new("/home/u/.config/herdr/sessions/loopherd-dev/herdr.sock");
    assert_eq!(
        check_inherited_socket(Some(dev), dev, Path::new(LIVE)),
        Ok(())
    );
}

#[test]
fn guard_rejects_an_inherited_live_socket() {
    let dev = Path::new("/home/u/.config/herdr/sessions/loopherd-dev/herdr.sock");
    let live = Path::new(LIVE);
    assert!(check_inherited_socket(Some(live), dev, live).is_err());
}

#[test]
fn guard_rejects_a_run_outside_herdr_dev() {
    let dev = Path::new("/home/u/.config/herdr/sessions/loopherd-dev/herdr.sock");
    assert!(check_inherited_socket(None, dev, Path::new(LIVE)).is_err());
}

#[test]
fn guard_rejects_a_dev_socket_symlinked_to_the_live_socket() {
    let home = tempfile::tempdir().unwrap();
    let live = home.path().join(".config/herdr/herdr.sock");
    let dev = home
        .path()
        .join(".config/herdr/sessions/loopherd-dev/herdr.sock");
    std::fs::create_dir_all(dev.parent().unwrap()).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&live).unwrap();
    std::os::unix::fs::symlink(&live, &dev).unwrap();

    let err = check_inherited_socket(Some(&dev), &dev, &live).unwrap_err();
    assert!(err.contains("live socket"), "{err}");
}

fn mailbox_lines(state: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(state.join(format!("loopherd/reports/{name}/mailbox.jsonl")))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn stops(state: &Path, name: &str) -> Vec<Value> {
    mailbox_lines(state, name)
        .into_iter()
        .filter(|e| e["kind"] == "stop")
        .collect()
}

/// A member spawned into the dev session with Stop hooks from a `--settings`
/// file, recording into `state`; `live_state` holds the same pane under the
/// live herdr's socket, to show the hook keeps the two apart.
struct Hooked {
    state: tempfile::TempDir,
    live_state: tempfile::TempDir,
    name: String,
    _cleanup: CloseTab,
}

const SLEEPER: &str = "Run `sleep 30` with the Bash tool and run_in_background set to true. \
     Then end your turn at once: don't wait for it or check on it. \
     When it finishes, reply with just the word done.";

/// A member running [`SLEEPER`], denied the tools that could keep it paused
/// past its shells.
fn spawn_sleeper(tag: &str) -> Hooked {
    spawn_hooked_with(
        tag,
        SLEEPER,
        &["--disallowedTools", "CronCreate,ScheduleWakeup,Monitor"],
    )
}

/// `claude_args` go to the member's Claude after the `--settings` file.
fn spawn_hooked_with(tag: &str, prompt: &str, claude_args: &[&str]) -> Hooked {
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let live_state = tempfile::tempdir().unwrap();
    let name = format!("lh-live-{tag}-{}", std::process::id());
    let cleanup = CloseTab(name.clone());
    let hook = |state: &Path| {
        format!(
            "XDG_STATE_HOME='{}' '{}' stop-hook || true",
            state.display(),
            env!("CARGO_BIN_EXE_loopherd")
        )
    };
    let settings = state.path().join("settings.json");
    let session_hooks = serde_json::json!([{"hooks": [{
        "type": "command",
        "command": format!(
            "XDG_STATE_HOME='{}' '{}' session-hook || true",
            state.path().display(),
            env!("CARGO_BIN_EXE_loopherd")
        ),
        "timeout": 10,
    }]}]);
    let hooks = serde_json::json!([{"hooks": [
        {"type": "command", "command": hook(state.path()), "timeout": 10},
        {"type": "command", "command": hook(live_state.path()), "timeout": 10},
        {"type": "command", "command": format!("echo $CLAUDE_PID >> '{}'", state.path().join("stop-pids").display()), "timeout": 10},
    ]}]);
    std::fs::write(
        &settings,
        serde_json::json!({
            "hooks": {"Stop": hooks, "StopFailure": hooks, "SessionStart": session_hooks},
            "permissions": {"allow": ["Bash(sleep:*)", "Bash(claude:*)"]},
        })
        .to_string(),
    )
    .unwrap();

    let out = spawn(
        state.path(),
        &[
            "--repo",
            env!("CARGO_MANIFEST_DIR"),
            "--name",
            &name,
            "--workspace",
            &workspace,
            "--prompt",
            prompt,
        ],
        &[&["--settings", settings.to_str().unwrap()], claude_args].concat(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let entry = ledger_entry(state.path(), &name);
    assert_eq!(entry["socket"], dev_socket().to_str().unwrap());
    assert_eq!(mailbox_lines(state.path(), &name)[0]["kind"], "start");

    let mut live_entry = entry.clone();
    live_entry["socket"] = live_socket().to_str().unwrap().into();
    std::fs::create_dir_all(live_state.path().join("loopherd")).unwrap();
    std::fs::write(
        live_state.path().join("loopherd/ledger.json"),
        serde_json::json!({ &name: live_entry }).to_string(),
    )
    .unwrap();
    Hooked {
        state,
        live_state,
        name,
        _cleanup: cleanup,
    }
}

impl Hooked {
    fn assert_live_state_untouched(&self) {
        assert!(
            !self.live_state.path().join("loopherd/reports").exists(),
            "the live-socket hook recorded a stop"
        );
    }
}

#[test]
fn the_stop_hook_records_a_paused_stop_then_a_finished_one() {
    if !live_enabled() {
        return;
    }
    let member = spawn_sleeper("stop");
    let state = member.state.path();

    // The member may start more than one shell, each ending in a paused stop.
    let finished =
        |s: &Value| s["background"] == serde_json::json!({"shells": 0, "subagents": 0, "other": 0});
    let stops = wait_for(state, &member.name, |stops| {
        stops.last().is_some_and(finished)
    });
    assert!(stops.len() >= 2, "{stops:?}");
    assert!(
        stops[0]["background"]["shells"].as_u64() >= Some(1),
        "{stops:?}"
    );
    assert!(stops.last().is_some_and(finished), "{stops:?}");
    assert_eq!(stops.last().unwrap()["crons"], 0, "{stops:?}");
    member.assert_live_state_untouched();
}

#[test]
fn watch_wakes_paused_then_a_rearmed_watch_wakes_finished() {
    if !live_enabled() {
        return;
    }
    let member = spawn_sleeper("watch");
    let state = member.state.path();
    // The member's hooks carry an XDG_STATE_HOME prefix, so give watch's
    // installed-hook check a plain one.
    let check = state.join("installed.json");
    let out = dev(env!("CARGO_BIN_EXE_loopherd"))
        .args(["install-hook", "--settings", check.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let watch = || {
        let out = dev(env!("CARGO_BIN_EXE_loopherd"))
            .env("XDG_STATE_HOME", state)
            .args([
                "watch",
                "--timeout",
                "180",
                "--settings",
                check.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let paused = watch();
    let pending = paused
        .strip_prefix(&format!("{} paused  ", member.name))
        .unwrap_or_else(|| panic!("{paused:?}"));
    assert!(pending.contains(" shell"), "{paused:?}");
    assert_eq!(watch(), format!("{} finished  no report\n", member.name));
    member.assert_live_state_untouched();
}

/// Polls `name`'s stops until `done` holds of them or four minutes pass.
fn wait_for(state: &Path, name: &str, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(240);
    loop {
        let stops = stops(state, name);
        if done(&stops) || std::time::Instant::now() >= deadline {
            return stops;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn wait_for_stops(state: &Path, name: &str, count: usize) -> Vec<Value> {
    wait_for(state, name, |stops| stops.len() >= count)
}

fn say(name: &str, text: &str) {
    herdr_ok(&["agent", "prompt", name, text]);
}

#[test]
fn only_the_members_own_stops_are_filed_across_a_nested_claude_and_a_branch() {
    if !live_enabled() {
        return;
    }
    let member = spawn_hooked_with("branch", "Reply with just the word zero.", &[]);
    let state = member.state.path();
    let settings = state.join("settings.json");

    let first = wait_for_stops(state, &member.name, 1);
    assert_eq!(first.len(), 1, "{first:?}");
    let entry = ledger_entry(state, &member.name);
    assert!(entry["process"]["pid"].is_u64(), "unclaimed: {entry}");
    let session = entry["session_id"].clone();
    assert!(session.is_string(), "{session}");

    let nested_out = state.join("nested.out");
    say(
        &member.name,
        &format!(
            "Run `claude -p {} --resume {} --settings {} 'Reply with just ok.' > {}` \
             with the Bash tool and wait for it. Then reply with just the word one.",
            MODEL.join(" "),
            session.as_str().unwrap(),
            settings.display(),
            nested_out.display()
        ),
    );
    wait_for_stops(state, &member.name, 2);
    std::thread::sleep(std::time::Duration::from_secs(10));
    let all = stops(state, &member.name);
    assert_eq!(all.len(), 2, "a nested stop was filed: {all:?}");
    let nested = std::fs::read_to_string(&nested_out).unwrap_or_default();
    assert!(!nested.trim().is_empty(), "the nested claude never ran");
    let pids = std::fs::read_to_string(state.join("stop-pids")).unwrap();
    let distinct: std::collections::BTreeSet<_> = pids.split_whitespace().collect();
    assert_eq!(
        distinct.len(),
        2,
        "the nested claude's Stop hook never fired: {pids}"
    );

    say(&member.name, "/branch");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    // The new session can show before Claude's input is ready for a prompt.
    let branched = || {
        let status =
            herdr_ok(&["agent", "get", &member.name])["result"]["agent"]["agent_status"].clone();
        ledger_entry(state, &member.name)["session_id"] != session
            && (status == "idle" || status == "done")
    };
    while !branched() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    say(&member.name, "Reply with just the word two.");

    let all = wait_for_stops(state, &member.name, 3);
    assert_eq!(all.len(), 3, "{all:?}");
    let branched = ledger_entry(state, &member.name)["session_id"].clone();
    assert_ne!(branched, session, "the ledger did not follow /branch");
    assert_eq!(all[2]["session"], branched, "{all:?}");
    member.assert_live_state_untouched();
}

#[test]
fn a_leads_question_labels_its_claude_pane_until_a_typed_prompt() {
    if !live_enabled() {
        return;
    }
    let workspace = assert_dev_session();
    let state = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let name = format!("lh-live-label-{}", std::process::id());
    let _cleanup = CloseTab(name.clone());
    let out = spawn(
        state.path(),
        &[
            "--repo",
            env!("CARGO_MANIFEST_DIR"),
            "--name",
            &name,
            "--workspace",
            &workspace,
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let ledger = state.path().join("loopherd/ledger.json");
    let mut entries: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    entries[&name]["role"] = "lead".into();
    entries[&name]["herd"] = "cards".into();
    std::fs::write(&ledger, entries.to_string()).unwrap();
    std::fs::write(
        config.path().join("config.toml"),
        "[notify]\nenabled = true\nherdr = false\npane_label = true\n",
    )
    .unwrap();
    let pane = entries[&name]["pane_id"].as_str().unwrap().to_string();
    // A lead's report goes through its broker, which labels its pane.
    let mut broker = dev(env!("CARGO_BIN_EXE_loopherd"));
    broker
        .env("XDG_STATE_HOME", state.path())
        .env("LOOPHERD_CONFIG_DIR", config.path());
    let _broker = Broker::start(broker, config.path(), &name, "cards");
    let in_pane = |args: &[&str]| {
        let mut cmd = dev(env!("CARGO_BIN_EXE_loopherd"));
        cmd.env("XDG_STATE_HOME", state.path())
            .env("LOOPHERD_CONFIG_DIR", config.path())
            .env("HERDR_PANE_ID", &pane)
            .args(args);
        cmd
    };
    let prompt_hook = |prompt: &str| {
        let input = serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt});
        let mut child = in_pane(&["prompt-hook"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    };
    let shown = || herdr_ok(&["pane", "get", &pane])["result"]["pane"].clone();

    let out = in_pane(&["report", "--kind", "question", "which DB?"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    let labelled = shown();
    assert_eq!(labelled["display_agent"], format!("{name} asks: which DB?"));
    assert_ne!(labelled["agent_status"], "blocked");
    let listed = herdr_ok(&["agent", "list"])["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["pane_id"] == pane.as_str())
        .cloned()
        .unwrap();
    assert_eq!(listed["display_agent"], format!("{name} asks: which DB?"));
    assert_eq!(listed["name"], name.as_str());
    assert_ne!(listed["agent_status"], "blocked");

    prompt_hook("<task-notification>\n<status>completed</status>\n</task-notification>");
    assert_eq!(shown()["display_agent"], format!("{name} asks: which DB?"));
    prompt_hook("use postgres");
    assert!(shown()["display_agent"].is_null(), "{}", shown());
}

fn poll<T>(secs: u64, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Some(found) = check() {
            return Some(found);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Runs a herdr command that prints nothing on success.
fn herdr_quiet(args: &[&str]) {
    let out = dev("herdr").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "herdr {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn visible(pane: &str) -> String {
    let out = dev("herdr")
        .args(["pane", "read", pane, "--source", "visible"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn s_in_a_view_pane_starts_the_shepherd_beside_it_then_focuses_it() {
    if !live_enabled() {
        return;
    }
    // One after the other: each starts the dev session's one `shepherd`.
    s_starts_the_shepherd_then_focuses_it(None);
    s_starts_the_shepherd_then_focuses_it(Some("stacked"));
}

/// Presses `s` in a view in a new tab of a workspace of its own, with
/// `view.layout` set to `layout`, checks the shepherd starts on its side,
/// that `s` then focuses it, and that `v` moves it to the other side with
/// its Claude still running.
fn s_starts_the_shepherd_then_focuses_it(layout: Option<&str>) {
    assert_dev_session();
    let shepherd_before = dev("herdr").args(["agent", "get", "shepherd"]).output();
    assert!(
        !shepherd_before.unwrap().status.success(),
        "loopherd-dev already has an agent named shepherd; close it first"
    );
    // Not the shared workspace: parallel tests open and close tabs there,
    // which would break the tab count and active tab checked around `v`.
    let created = herdr_ok(&[
        "workspace",
        "create",
        "--cwd",
        env!("CARGO_MANIFEST_DIR"),
        "--label",
        &format!("lh-live-shepherd-{}", std::process::id()),
        "--no-focus",
    ]);
    let workspace = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _close_workspace = CloseWorkspace(workspace.clone());
    let (state, config) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    if let Some(layout) = layout {
        let text = format!("[view]\nlayout = \"{layout}\"\n");
        std::fs::write(config.path().join("config.toml"), text).unwrap();
    }
    let tab = herdr_ok(&[
        "tab",
        "create",
        "--workspace",
        &workspace,
        "--cwd",
        env!("CARGO_MANIFEST_DIR"),
        "--label",
        &format!("lh-live-shepherd-{}", std::process::id()),
        "--no-focus",
    ]);
    let _cleanup = CloseTabId(tab["result"]["tab"]["tab_id"].as_str().unwrap().into());
    let view = tab["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    poll(15, || (!visible(&view).trim().is_empty()).then_some(())).expect("no shell prompt");
    let command = format!(
        "XDG_STATE_HOME={} LOOPHERD_CONFIG_DIR={} {} view",
        state.path().display(),
        config.path().display(),
        env!("CARGO_BIN_EXE_loopherd"),
    );
    herdr_quiet(&["pane", "run", &view, &command]);
    poll(15, || visible(&view).contains("q quit").then_some(())).expect("no view drawn");

    herdr_quiet(&["pane", "send-keys", &view, "s"]);

    let shepherd = poll(90, || {
        let out = dev("herdr")
            .args(["agent", "get", "shepherd"])
            .output()
            .ok()?;
        out.status.success().then(|| json(&out))
    })
    .expect("no shepherd started");
    let started = shepherd["result"]["agent"]["pane_id"].as_str().unwrap();
    let tab_layout = herdr_ok(&["pane", "layout", "--pane", &view]);
    let rect = |pane: &str| {
        let panes = tab_layout["result"]["layout"]["panes"].as_array().unwrap();
        panes.iter().find(|p| p["pane_id"] == pane).unwrap()["rect"].clone()
    };
    let (shepherd, view_rect) = (rect(started), rect(&view));
    let (along, across, size) = match layout {
        None => ("x", "y", "width"),
        Some(_) => ("y", "x", "height"),
    };
    assert_eq!(shepherd[across], view_rect[across], "{tab_layout}");
    let shepherd_first = shepherd[along].as_u64() < view_rect[along].as_u64();
    assert_eq!(shepherd_first, layout.is_none(), "{tab_layout}");
    assert!(
        view_rect[size].as_u64() < shepherd[size].as_u64(),
        "{tab_layout}"
    );
    poll(90, || {
        visible(&view)
            .contains("s: shepherd, started in")
            .then_some(())
    })
    .unwrap_or_else(|| panic!("{}", visible(&view)));

    herdr_quiet(&["pane", "send-keys", &view, "s"]);

    poll(15, || {
        visible(&view)
            .contains("s: shepherd, live in")
            .then_some(())
    })
    .unwrap_or_else(|| panic!("{}", visible(&view)));
    let panes = herdr_ok(&["pane", "list", "--workspace", &workspace]);
    let in_tab = panes["result"]["panes"].as_array().unwrap().iter();
    let tab_id = &tab["result"]["tab"]["tab_id"];
    assert_eq!(
        in_tab.filter(|p| p["tab_id"] == *tab_id).count(),
        2,
        "{panes}"
    );

    let claude = claude_in(started);
    let others = match layout {
        None => ["stacked", "side-by-side"],
        Some(_) => ["side-by-side", "stacked"],
    };
    for (press, switched_to) in others.into_iter().enumerate() {
        let tabs = herdr_ok(&["tab", "list", "--workspace", &workspace])["result"]["tabs"].clone();
        let active_tab = |workspaces: Value| {
            let workspaces = workspaces["result"]["workspaces"]
                .as_array()
                .unwrap()
                .clone();
            let here = workspaces
                .into_iter()
                .find(|w| w["workspace_id"] == workspace.as_str());
            here.unwrap()["active_tab_id"].clone()
        };
        let active = active_tab(herdr_ok(&["workspace", "list"]));
        herdr_quiet(&["pane", "send-keys", &view, "v"]);

        poll(15, || {
            let saved = std::fs::read_to_string(config.path().join("config.toml")).ok()?;
            let shown = visible(&view).contains(&format!("switched to {switched_to}"));
            (shown && saved.contains(&format!("layout = \"{switched_to}\""))).then_some(())
        })
        .unwrap_or_else(|| panic!("press {press}: {}", visible(&view)));
        let tab_layout = herdr_ok(&["pane", "layout", "--pane", &view]);
        let panes = tab_layout["result"]["layout"]["panes"].as_array().unwrap();
        let rect =
            |pane: &str| panes.iter().find(|p| p["pane_id"] == pane).unwrap()["rect"].clone();
        let (shepherd, view_rect) = (rect(started), rect(&view));
        let (along, across, size) = match switched_to {
            "stacked" => ("y", "x", "height"),
            _ => ("x", "y", "width"),
        };
        assert_eq!(shepherd[across], view_rect[across], "{tab_layout}");
        let shepherd_first = shepherd[along].as_u64() < view_rect[along].as_u64();
        assert_eq!(
            shepherd_first,
            switched_to == "side-by-side",
            "{tab_layout}"
        );
        assert!(
            view_rect[size].as_u64() < shepherd[size].as_u64(),
            "{tab_layout}"
        );
        assert_eq!(
            tab_layout["result"]["layout"]["focused_pane_id"],
            view.as_str(),
            "press {press} left focus off the view: {tab_layout}"
        );
        assert_eq!(
            active_tab(herdr_ok(&["workspace", "list"])),
            active,
            "press {press} brought a tab forward"
        );
        let tabs_after =
            herdr_ok(&["tab", "list", "--workspace", &workspace])["result"]["tabs"].clone();
        assert_eq!(
            tabs_after.as_array().unwrap().len(),
            tabs.as_array().unwrap().len(),
            "press {press} left a tab behind: {tabs_after}"
        );
        assert_eq!(
            claude_in(started),
            claude,
            "the shepherd's Claude restarted"
        );
    }
}

/// `pane`'s top-level Claude: the shell's child running `claude`.
fn claude_in(pane: &str) -> (u32, u64) {
    let info = herdr_ok(&["pane", "process-info", "--pane", pane]);
    let shell = info["result"]["process_info"]["shell_pid"]
        .as_u64()
        .unwrap();
    let children = std::fs::read_to_string(format!("/proc/{shell}/task/{shell}/children")).unwrap();
    let pid: u32 = children
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .find(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "claude")
        })
        .expect("no claude under the pane's shell");
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start = stat
        .rsplit(") ")
        .next()
        .unwrap()
        .split(' ')
        .nth(19)
        .unwrap();
    (pid, start.parse().unwrap())
}

fn shepherd_json(state: &Path) -> Value {
    let text = std::fs::read_to_string(state.join("loopherd/shepherd.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Rewrites the shepherd's record under the lock its hooks and waiter take.
fn edit_shepherd_json(state: &Path, change: impl FnOnce(&mut Value)) {
    use std::os::fd::AsRawFd;
    let lock = std::fs::File::create(state.join("loopherd/shepherd.json.lock")).unwrap();
    // SAFETY: flock on a descriptor `lock` keeps open; closing it unlocks.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut record = shepherd_json(state);
    change(&mut record);
    std::fs::write(state.join("loopherd/shepherd.json"), record.to_string()).unwrap();
}

#[test]
fn a_shepherd_with_self_restart_on_clears_and_resumes_itself_after_its_handoff() {
    if !live_enabled() {
        return;
    }
    let label = assert_dev_session();
    let workspaces = herdr_ok(&["workspace", "list"]);
    let workspace = workspaces["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["label"] == label.as_str())
        .unwrap()["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let config = root.path().join("config");
    let claude = root.path().join("claude");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[shepherd]\nself_restart = true\n",
    )
    .unwrap();
    let loopherd = env!("CARGO_BIN_EXE_loopherd");
    let settings = claude.join("settings.json");
    let out = dev(loopherd)
        .args(["install-hook", "--settings", settings.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // The arm reads its UserPromptSubmit hook from these settings, not the human's.
    let arm = root.path().join("arm.sh");
    fakes::executable(
        &arm,
        format!(
            "#!/bin/sh\nCLAUDE_CONFIG_DIR={} exec {loopherd} restart --self\n",
            claude.display()
        ),
    );

    let name = format!("lh-live-shepherd-{}", std::process::id());
    let tab = herdr_ok(&[
        "tab",
        "create",
        "--workspace",
        &workspace,
        "--cwd",
        env!("CARGO_MANIFEST_DIR"),
        "--label",
        &name,
        "--no-focus",
        "--env",
        &format!("XDG_STATE_HOME={}", state.display()),
        "--env",
        &format!("LOOPHERD_CONFIG_DIR={}", config.display()),
    ]);
    let _cleanup = CloseTabId(tab["result"]["tab"]["tab_id"].as_str().unwrap().into());
    let pane = tab["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{tab}"))
        .to_string();
    // Haiku may run the arm through a shell; any other form still asks, and fails the wait as `blocked`.
    let allowed = ["", "sh ", "bash "].map(|via| format!("Bash({via}{})", arm.display()));
    let mut started = None;
    for _ in 0..20 {
        let out = dev("herdr")
            .args([
                "agent", "start", &name, "--kind", "claude", "--pane", &pane, "--",
            ])
            .args(MODEL)
            // Auto mode offers a dialog of its own after a turn, which herdr shows as blocked.
            .args(["--permission-mode", "manual"])
            .args(["--setting-sources", "project", "--settings"])
            .arg(&settings)
            .arg("--allowedTools")
            .args(&allowed)
            .output()
            .unwrap();
        if out.status.success() {
            started = Some(out);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(started.is_some(), "claude never started in {pane}");
    let session = herdr_ok(&["agent", "get", &name])["result"]["agent"]["agent_session"]["value"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let (pid, start) = claude_in(&pane);

    std::fs::create_dir_all(state.join("loopherd/handoffs/shepherd")).unwrap();
    let record = serde_json::json!({
        "pane": pane, "socket": dev_socket(), "process": {"pid": pid, "start": start},
        "session": session, "at": "2026-01-01T00:00:00Z", "used": false,
    });
    std::fs::write(state.join("loopherd/shepherd.json"), record.to_string()).unwrap();
    std::fs::write(
        state.join("loopherd/handoffs/shepherd/handoff.md"),
        "## Next steps\nReply with just the word resumed.\n",
    )
    .unwrap();

    herdr_ok(&[
        "agent",
        "prompt",
        &name,
        &format!(
            "Run this exact shell command with the Bash tool: {} — then reply with just the word armed.",
            arm.display()
        ),
    ]);
    // A spawn error reads as the screen's text, so it lands in a failure message rather than replacing it.
    let screen = || match dev("herdr")
        .args([
            "pane", "read", &pane, "--source", "visible", "--format", "text",
        ])
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Err(e) => format!("herdr pane read {pane} failed to spawn: {e}"),
    };
    let last_get = std::cell::RefCell::new(None::<std::io::Result<Output>>);
    // Read tolerantly: a busy socket or a cut-off reply under full-suite load reads as Null.
    let agent = || {
        let out = dev("herdr").args(["agent", "get", &name]).output();
        let agent = out
            .as_ref()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok())
            .map_or(Value::Null, |v| v["result"]["agent"].clone());
        *last_get.borrow_mut() = Some(out);
        agent
    };
    // For failure messages: the last poll's raw reply, so a Null status comes with herdr's own words.
    let last_agent_get = || match &*last_get.borrow() {
        None => format!("herdr agent get {name}: never polled"),
        Some(Err(e)) => format!("herdr agent get {name} failed to spawn: {e}"),
        Some(Ok(out)) => format!(
            "herdr agent get {name} ({}): {}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    };
    // The turn's end, not a guess at its length: a dialog never ends it, so a blocked agent fails now.
    // `no stop (status idle)` with the prompt still in the input box means it was never submitted.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let record = 'stop: loop {
        let record = shepherd_json(&state);
        if record["stop"]["at"].is_string() {
            break record;
        }
        let mut status = agent()["agent_status"].clone();
        // Without herdr's hook, post-turn UI can read as blocked just before the Stop hook writes.
        let grace = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while status == "blocked" {
            let record = shepherd_json(&state);
            if record["stop"]["at"].is_string() {
                break 'stop record;
            }
            assert!(
                std::time::Instant::now() < grace,
                "blocked before its stop:\n{}",
                screen()
            );
            std::thread::sleep(std::time::Duration::from_secs(1));
            status = agent()["agent_status"].clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no stop (status {status}): {record}\n{}\n{}",
            last_agent_get(),
            screen()
        );
        std::thread::sleep(std::time::Duration::from_secs(1));
    };
    let armed = record["self_restart"]["armed"].as_str();
    assert!(
        armed.is_some_and(|a| record["stop"]["at"].as_str().unwrap() >= a),
        "the turn ended unarmed: {record}\n{}",
        screen()
    );
    // Past the human's 5 minutes, which aren't configurable.
    edit_shepherd_json(&state, |record| {
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 60);
        record["self_restart"]["armed"] =
            humantime::format_rfc3339_nanos(earlier).to_string().into();
        record["stop"]["at"] = humantime::format_rfc3339_nanos(std::time::SystemTime::now())
            .to_string()
            .into();
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let record = shepherd_json(&state);
        let attempt = &record["self_restart"]["state"];
        assert_ne!(attempt, "gave_up", "{record}");
        if attempt == "restarted" {
            break;
        }
        // Read once at the deadline: polling herdr while loopherd clears and resumes the agent adds nothing.
        if std::time::Instant::now() >= deadline {
            agent();
            panic!(
                "no self-restart: {record}\n{}\n{}",
                last_agent_get(),
                screen()
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let record = shepherd_json(&state);
    assert_eq!(record["used"], true, "{record}");
    assert!(record["self_restart"].get("why").is_none(), "{record}");
    assert!(record["last_self_restart"].is_string(), "{record}");
    assert!(state.join("loopherd/handoffs/shepherd/prev.md").is_file());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // Sent, not left in the input box: `❯ go` in the transcript and a bare `❯` below it.
    let sent_go = |screen: &str| {
        let prompts: Vec<&str> = screen
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with('❯'))
            .collect();
        prompts.contains(&"❯ go") && prompts.last() == Some(&"❯")
    };
    let mut seen = screen();
    while !sent_go(&seen) {
        assert!(std::time::Instant::now() < deadline, "no go:\n{seen}");
        std::thread::sleep(std::time::Duration::from_secs(1));
        seen = screen();
    }
}

/// Herd cards, the default shepherd's, and herd prs, whose file names
/// shepherd-prs, each with one member recorded on the dev herdr.
struct TwoShepherds {
    state: tempfile::TempDir,
    config: tempfile::TempDir,
    cards: tempfile::TempDir,
    prs: tempfile::TempDir,
}

impl TwoShepherds {
    fn new() -> TwoShepherds {
        let (state, config) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (cards, prs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let herds = config.path().join("herds");
        std::fs::create_dir_all(&herds).unwrap();
        let repo =
            |dir: &tempfile::TempDir| format!("repo = {:?}\n", dir.path().display().to_string());
        std::fs::write(herds.join("cards.toml"), repo(&cards)).unwrap();
        let prs_file = format!("shepherd = \"prs\"\n{}", repo(&prs));
        std::fs::write(herds.join("prs.toml"), prs_file).unwrap();
        let member = |name: &str, herd: &str, pane: &str| {
            serde_json::json!({
                "name": name, "pane_id": pane, "session_id": null, "repo": "/",
                "worktree": null, "workspace": "w999", "prompt": null, "prompt_sent": true,
                "created": "2026-12-19T00:00:00Z", "herd": herd,
                "socket": dev_socket().to_str().unwrap(),
            })
        };
        let ledger = serde_json::json!({
            "lh-cards": member("lh-cards", "cards", "w999:p1"),
            "lh-prs": member("lh-prs", "prs", "w999:p2"),
        });
        std::fs::create_dir_all(state.path().join("loopherd")).unwrap();
        std::fs::write(
            state.path().join("loopherd/ledger.json"),
            ledger.to_string(),
        )
        .unwrap();
        let world = TwoShepherds {
            state,
            config,
            cards,
            prs,
        };
        let out = world
            .loopherd(world.cards.path())
            .args(["install-hook", "--settings"])
            .arg(world.settings())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        world
    }

    fn settings(&self) -> PathBuf {
        self.state.path().join("settings.json")
    }

    fn loopherd(&self, cwd: &Path) -> Command {
        let mut cmd = dev(env!("CARGO_BIN_EXE_loopherd"));
        cmd.current_dir(cwd)
            .env("XDG_STATE_HOME", self.state.path())
            .env("LOOPHERD_CONFIG_DIR", self.config.path());
        cmd
    }

    /// A watch started from `cwd`, outside any pane, so its herds' repos name it.
    fn watch_from(&self, cwd: &Path) -> std::process::Child {
        self.loopherd(cwd)
            .args(["watch", "--timeout", "60", "--settings"])
            .arg(self.settings())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn ask(&self, member: &str, text: &str) {
        let out = self
            .loopherd(self.cards.path())
            .args(["report", "--kind", "question", "--as", member, text])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

/// Kills the watch when dropped, so a failed assertion leaves none running.
struct KillChild(Option<std::process::Child>);

impl KillChild {
    fn wait(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for KillChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn asked(out: &Output) -> Vec<String> {
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(|l| l.split(" question ").next().unwrap().to_string())
        .collect()
}

#[test]
fn two_shepherds_watches_on_one_state_dir_each_wake_only_for_their_own_herd() {
    if !live_enabled() {
        return;
    }
    assert_dev_session();
    let world = TwoShepherds::new();
    let mut default = KillChild(Some(world.watch_from(world.cards.path())));
    let prs = KillChild(Some(world.watch_from(world.prs.path())));
    std::thread::sleep(std::time::Duration::from_secs(3));

    world.ask("lh-prs", "which pr?");
    let prs = prs.wait();
    std::thread::sleep(std::time::Duration::from_secs(5));
    let still_asleep = default.0.as_mut().unwrap().try_wait().unwrap().is_none();
    world.ask("lh-cards", "which card?");
    let default = default.wait();

    assert!(
        still_asleep,
        "the default's watch woke for prs: {default:?}"
    );
    assert_eq!(asked(&prs), ["lh-prs"]);
    assert_eq!(asked(&default), ["lh-cards"]);
    let reports = world.state.path().join("loopherd/reports");
    assert!(reports.join("watch.lock").exists());
    assert!(reports.join("watch-shepherd-prs.lock").exists());
}
