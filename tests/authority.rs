//! `loopherd authority pair|join|devices|revoke` through the binary, against a running `serve`.

#[cfg(unix)] // only a test of a sandboxed lead starts one
mod brokers;
mod common;
mod fakes;
mod no_herdr;
#[allow(dead_code)]
#[path = "../src/serve/tls.rs"]
mod tls;

use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A machine: its own config and state dirs, and a `bin` of fakes as all of `PATH` beyond the system's.
struct Machine(tempfile::TempDir);

impl Machine {
    fn new() -> Self {
        let machine = Machine(tempfile::tempdir().unwrap());
        std::fs::create_dir_all(machine.bin()).unwrap();
        machine
    }

    fn config(&self) -> PathBuf {
        self.0.path().join("config")
    }

    fn state(&self) -> PathBuf {
        self.0.path().join("state").join("loopherd")
    }

    fn bin(&self) -> PathBuf {
        self.0.path().join("bin")
    }

    fn claude(&self) -> PathBuf {
        self.0.path().join("claude")
    }

    /// The only roots the machine trusts: none until a test writes some.
    fn roots(&self) -> PathBuf {
        self.0.path().join("roots.pem")
    }

    fn loopherd(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        command
            .args(args)
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.0.path().join("state"))
            .env("HOME", self.0.path())
            .env("CLAUDE_CONFIG_DIR", self.claude())
            .env("PATH", fakes::path_with([self.bin()]))
            .env("HERDR_SOCKET_PATH", self.0.path().join("no-herdr.sock"))
            .env("SSL_CERT_FILE", self.roots())
            .env_remove("SSL_CERT_DIR")
            .env_remove("HERDR_BIN_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF")
            .env("USER", "dana")
            .env("USERNAME", "dana");
        command
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut all = vec!["authority"];
        all.extend(args);
        self.loopherd(&all)
    }

    fn run(&self, args: &[&str], stdin: &str) -> (String, String, Option<i32>) {
        let mut all = vec!["authority"];
        all.extend(args);
        self.run_loopherd(&all, stdin)
    }

    fn run_loopherd(&self, args: &[&str], stdin: &str) -> (String, String, Option<i32>) {
        let mut child = self
            .loopherd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        common::feed_stdin(child.stdin.take().unwrap(), stdin.as_bytes());
        let output = child.wait_with_output().unwrap();
        (
            String::from_utf8_lossy(&output.stdout).into(),
            String::from_utf8_lossy(&output.stderr).into(),
            output.status.code(),
        )
    }
}

/// A running `serve`, stopped when dropped.
struct Served(Child);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(desktop: &Machine) -> (Served, String) {
    serve_on(desktop, "127.0.0.1:0")
}

/// [`serve_as_is`], sharing each herd `desktop` defines by then unless its config says which.
fn serve_on(desktop: &Machine, listen: &str) -> (Served, String) {
    let config = desktop.config().join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap_or("host = \"desktop\"\n".into());
    let herds = std::fs::read_dir(desktop.config().join("herds"));
    let herds = herds.into_iter().flatten().map(|f| f.unwrap().path());
    let shared = herds
        .filter(|path| path.extension().is_some_and(|e| e == "toml"))
        .map(|path| format!("{} = true\n", path.file_stem().unwrap().to_str().unwrap()));
    if !text.contains("[shared]") && !text.contains("shared_on") {
        text.insert_str(0, "shared_on = \"serve\"\n");
        text += &format!("\n[shared]\n{}", shared.collect::<String>());
        std::fs::create_dir_all(desktop.config()).unwrap();
        std::fs::write(&config, text).unwrap();
    }
    serve_as_is(desktop, listen)
}

/// Serves as `desktop`, the label its own CLI's device takes, unless its config names another.
fn serve_as_is(desktop: &Machine, listen: &str) -> (Served, String) {
    let config = desktop.config().join("config.toml");
    if !config.exists() {
        std::fs::create_dir_all(desktop.config()).unwrap();
        std::fs::write(&config, "host = \"desktop\"\n").unwrap();
    }
    let mut child = desktop
        .command(&["serve", "--listen", listen])
        .stdout(std::fs::File::create(desktop.0.path().join("serve.out")).unwrap())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let addr = line
        .strip_prefix("serving herd logs on ")
        .and_then(|rest| rest.split(',').next())
        .unwrap_or_else(|| panic!("{line}"))
        .to_string();
    (Served(child), format!("https://{addr}"))
}

fn code_in(said: &str) -> String {
    said.split_whitespace()
        .map(|word| word.trim_end_matches(','))
        .find(|word| {
            let groups: Vec<&str> = word.split('-').collect();
            groups.len() == 4 && groups.iter().all(|g| g.len() == 4)
        })
        .unwrap_or_else(|| panic!("no code in {said}"))
        .to_string()
}

/// The pin in the `join … --pin <hex>` command `pair` printed.
fn pin_in(said: &str) -> String {
    said.split_once("--pin ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no --pin in {said}"))
        .to_string()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_laptop_pairs_joins_is_listed_and_is_revoked() {
    let desktop = Machine::new();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);

    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    let pairing_code = code_in(&said);
    let pin = pin_in(&said);
    assert!(said.contains("10 minutes"), "{said}");
    let pairing = desktop.config().join("authority/pairing.json");
    let pending = std::fs::read_to_string(&pairing).unwrap();
    assert!(
        !pending.contains(&pairing_code.replace('-', "")),
        "{pending}"
    );
    let pending = read_json(&pairing);
    let keys: Vec<&String> = pending.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["code_sha256", "expires_at", "person"]);

    let (said, err, code) = laptop.run(
        &["join", &url, "--device", "laptop", "--pin", &pin],
        &format!("{pairing_code}\n"),
    );
    assert_eq!(code, Some(0), "{said}{err}");
    assert!(said.contains(&format!("joined {url} as laptop")), "{said}");
    let client = read_json(&laptop.config().join("authority/client.json"));
    assert_eq!(client["device"], "laptop");
    let config = std::fs::read_to_string(laptop.config().join("config.toml")).unwrap();
    assert_eq!(
        config,
        format!("authority = \"{url}\"\nhost = \"laptop\"\n")
    );
    assert!(!pairing.exists());

    let (said, err, code) = desktop.run(&["devices"], "");
    assert_eq!(code, Some(0), "{err}");
    let lines: Vec<&str> = said.lines().collect();
    assert!(
        lines.len() == 2
            && lines[0].starts_with("desktop  dana  paired 20")
            && lines[0].ends_with("  this machine")
            && lines[1].starts_with("laptop  dana  paired 20")
            && !lines[1].ends_with("this machine"),
        "{said}"
    );

    assert_eq!(
        desktop.run(&["revoke", "laptop"], ""),
        ("revoked laptop\n".into(), String::new(), Some(0))
    );
    let (said, _, _) = desktop.run(&["devices"], "");
    assert!(
        said.lines().count() == 1 && said.starts_with("desktop  "),
        "{said}"
    );
    let (_, err, code) = desktop.run(&["revoke", "laptop"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("no paired device named laptop"), "{err}");
}

fn join(desktop: &Machine, url: &str, person: Option<&str>, device: &str) {
    let mut args = vec!["pair"];
    args.extend(person.iter().flat_map(|p| ["--person", p]));
    let (said, err, code) = desktop.run(&args, "");
    assert_eq!(code, Some(0), "{err}");
    let laptop = Machine::new();
    let (said, err, code) = laptop.run(
        &["join", url, "--device", device, "--pin", &pin_in(&said)],
        &format!("{}\n", code_in(&said)),
    );
    assert_eq!(code, Some(0), "{said}{err}");
}

#[test]
fn pair_for_a_person_lists_them_with_their_role_github_login_and_devices() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let (said, _, _) = desktop.run(&["pair", "--person", "alice"], "");
    assert!(said.contains("for alice (operator)"), "{said}");
    join(&desktop, &url, Some("alice"), "alice-phone");
    join(&desktop, &url, None, "desk");
    let (said, err, code) = desktop.run(
        &[
            "people", "set", "alice", "--role", "owner", "--github", "alice-gh",
        ],
        "",
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said, "alice  owner  github alice-gh\n");

    let (said, err, code) = desktop.run(&["people"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        said,
        "dana  owner  devices desktop, desk\nalice  owner  github alice-gh  devices alice-phone\n"
    );
}

#[test]
fn serve_moves_devices_from_before_people_to_an_owner_named_from_user_once() {
    let desktop = Machine::new();
    let authority = desktop.config().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let devices = r#"{"devices": [{"name": "laptop", "token_sha256": "00", "paired_at": "2026-12-01T00:00:00Z"}]}"#;
    std::fs::write(authority.join("devices.json"), devices).unwrap();
    drop(serve(&desktop));
    drop(serve(&desktop));
    let (said, err, code) = desktop.run(&["people"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said, "dana  owner  devices laptop, desktop\n");
}

#[test]
fn remove_person_revokes_their_devices_and_is_refused_for_a_keeper_or_the_last_owner() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    join(&desktop, &url, Some("alice"), "alice-phone");
    let herds = desktop.config().join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    std::fs::write(
        herds.join("alpha.toml"),
        "repo = \"/r\"\nkeeper = \"alice\"\n",
    )
    .unwrap();
    std::fs::write(
        herds.join("beta.toml"),
        "repo = \"/r\"\nkeeper = \"alice\"\n",
    )
    .unwrap();

    let (_, err, code) = desktop.run(&["remove-person", "alice"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("alice keeps alpha, beta"), "{err}");
    let (_, err, code) = desktop.run(&["remove-person", "dana"], "");
    assert_eq!(code, Some(1));
    assert!(err.contains("dana is the authority's last owner"), "{err}");

    std::fs::remove_file(herds.join("alpha.toml")).unwrap();
    std::fs::remove_file(herds.join("beta.toml")).unwrap();
    let (said, err, code) = desktop.run(&["remove-person", "alice"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said, "removed alice, revoked alice-phone\n");
    let (said, _, _) = desktop.run(&["people"], "");
    let alice = said.lines().find(|l| l.starts_with("alice")).unwrap();
    assert!(alice.starts_with("alice  operator  removed 20"), "{said}");
    let (said, _, _) = desktop.run(&["devices"], "");
    assert!(!said.contains("alice-phone"), "{said}");
}

/// A desktop with herd `alpha`: its herd file, member `lh-1` in the ledger
/// with a done report in its mailbox, and a `herdr` showing it working.
fn desktop_with_a_herd() -> Machine {
    let desktop = Machine::new();
    let herds = desktop.config().join("herds");
    std::fs::create_dir_all(&herds).unwrap();
    std::fs::write(herds.join("alpha.toml"), "repo = \"/r\"\n").unwrap();
    let state = desktop.state();
    std::fs::create_dir_all(state.join("reports/lh-1")).unwrap();
    let ledger = r#"{"lh-1": {"name": "lh-1", "pane_id": "w1:p1", "session_id": "s1",
        "repo": "/desktop/r", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-12-17T00:00:00Z", "herd": "alpha"}}"#;
    std::fs::write(state.join("ledger.json"), ledger).unwrap();
    report(&desktop, "done", "PR #7 is up");
    let agents = r#"{"result": {"agents": [{"name": "lh-1", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "working", "agent_session": {"value": "s1"}}]}}"#;
    fakes::executable(
        &desktop.bin().join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"agent list\") echo '{agents}' ;;\n  *) exit 1 ;;\nesac\n"
        ),
    );
    desktop
}

fn report(desktop: &Machine, kind: &str, text: &str) {
    report_of(desktop, "lh-1", kind, text);
}

fn report_of(machine: &Machine, member: &str, kind: &str, text: &str) {
    let line = serde_json::json!({"at": "2026-12-17T10:00:00Z", "kind": kind, "text": text});
    mailed(machine, member, line);
}

/// Appends `line` to `member`'s mailbox on `machine`.
fn mailed(machine: &Machine, member: &str, line: Value) {
    use std::io::Write;
    let folder = machine.state().join("reports").join(member);
    std::fs::create_dir_all(&folder).unwrap();
    let mailbox = folder.join("mailbox.jsonl");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(mailbox)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn join_from(laptop: &Machine, desktop: &Machine, url: &str) {
    paired_with(desktop, laptop, url, true);
}

/// `status --json` on `laptop` once it shows `lh-1` with `status`, within ten seconds.
fn status_once(laptop: &Machine, status: &str) -> Value {
    status_showing(laptop, "status", status)
}

/// `status --json` on `laptop` once `lh-1`'s `key` reads `value`, within ten seconds.
fn status_showing(laptop: &Machine, key: &str, value: &str) -> Value {
    let start = Instant::now();
    loop {
        let (out, err, code) = laptop.run_loopherd(&["status", "--json"], "");
        let json: Value = serde_json::from_str(&out).unwrap_or_default();
        if json["herds"][0]["members"][0][key] == value {
            assert_eq!(code, Some(0), "{err}");
            return json;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{out}{err}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Runs loopherd with some arguments as a sandboxed member does.
#[cfg(unix)] // no sandbox hides the token on Windows
type AsMember<'a> = Box<dyn Fn(&[&str]) -> Command + 'a>;

/// loopherd on `laptop` in a sandbox as Linux makes one, which mounts an empty
/// directory over the token's and leaves only `writable` writable; `None`
/// where `bwrap` can't make it.
#[cfg(unix)] // no sandbox hides the token on Windows
fn in_bwrap<'a>(laptop: &'a Machine, writable: &[PathBuf]) -> Option<AsMember<'a>> {
    let private = laptop.config().join("authority/private");
    let mut bwrap = vec!["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"];
    bwrap.extend(["--unshare-pid", "--tmpfs", private.to_str().unwrap()]);
    for dir in writable {
        bwrap.extend(["--bind", dir.to_str().unwrap(), dir.to_str().unwrap()]);
    }
    let bwrap: Vec<String> = bwrap.into_iter().map(String::from).collect();
    let made = Command::new("bwrap").args(&bwrap).arg("true").output();
    if !made.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: bwrap can't make a sandbox here");
        return None;
    }
    Some(Box::new(move |args| {
        let member = laptop.loopherd(args);
        let mut command = Command::new("bwrap");
        command.args(&bwrap).arg("--").arg(member.get_program());
        command.args(member.get_args());
        for (name, value) in member.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
    }))
}

/// The ways a sandbox keeps `laptop`'s token from a command: as on Linux,
/// and unreadable, as on macOS.
#[cfg(unix)] // no sandbox hides the token on Windows
fn hidden_from_members(laptop: &Machine) -> Vec<AsMember<'_>> {
    use std::os::unix::fs::PermissionsExt;
    let mut ways: Vec<AsMember> = in_bwrap(laptop, &[]).into_iter().collect();
    ways.push(Box::new(move |args| {
        let token = laptop.config().join("authority/private/token.json");
        std::fs::set_permissions(token, std::fs::Permissions::from_mode(0o000)).unwrap();
        laptop.loopherd(args)
    }));
    ways
}

/// Gives `laptop` a lead of `alpha` in pane `w1:p-lead`, its broker running, and a
/// worker of its own in `w1:p-worker`; returns the broker and its requests' directory.
#[cfg(unix)] // no sandbox hides the token on Windows
fn with_lead_of_alpha(laptop: &Machine) -> (brokers::Broker, PathBuf) {
    let lead = "lead-alpha-laptop";
    let member = |name: &str, pane: &str| {
        serde_json::json!({
            "name": name, "pane_id": pane, "session_id": null, "repo": "/",
            "worktree": null, "workspace": "w1", "prompt": "go", "prompt_sent": true,
            "created": "2026-12-19T09:00:00Z", "herd": "alpha", "host": "laptop",
            "socket": laptop.0.path().join("no-herdr.sock"),
        })
    };
    let mut records = serde_json::json!({
        lead: member(lead, "w1:p-lead"), "pr-1": member("pr-1", "w1:p-worker"),
    });
    records[lead]["role"] = "lead".into();
    std::fs::write(laptop.state().join("ledger.json"), records.to_string()).unwrap();
    let requests = laptop.state().join("broker").join(lead).join("requests");
    std::fs::create_dir_all(&requests).unwrap();
    let broker = brokers::Broker::start(laptop.loopherd(&[]), &laptop.config(), lead, "alpha");
    (broker, requests)
}

#[cfg(unix)] // no sandbox hides the token on Windows
#[test]
fn a_joined_laptops_sandboxed_lead_tells_a_desktop_member_through_its_broker() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    let (_broker, requests) = with_lead_of_alpha(&laptop);
    let sandboxed = in_bwrap(&laptop, &[requests]);
    let plain: AsMember = Box::new(|args| laptop.loopherd(args));

    for member in sandboxed.into_iter().chain([plain]) {
        let mut tell = member(&["tell", "lh-1", "rebase"]);
        let out = tell.env("HERDR_PANE_ID", "w1:p-lead").output().unwrap();

        // The desktop ran it: only its own herdr, whose fake reads no pane, says this.
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("read lh-1's pane w1:p1"), "{err}");
    }
}

#[cfg(unix)] // no sandbox hides the token on Windows
#[test]
fn a_joined_laptops_sandboxed_lead_gets_its_own_herds_keys_through_its_broker() {
    let desktop = desktop_with_a_herd();
    std::fs::write(desktop.config().join("herds/beta.toml"), "repo = \"/b\"\n").unwrap();
    let (served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    once_published(&laptop, &["alpha", "beta"]);
    let (_broker, requests) = with_lead_of_alpha(&laptop);
    let sandboxed = in_bwrap(&laptop, &[requests]);
    let hidden = sandboxed.is_some();
    let plain: AsMember = Box::new(|args| laptop.loopherd(args));
    let members: Vec<AsMember> = sandboxed.into_iter().chain([plain]).collect();
    let get = |member: &AsMember, pane: &str, herd: &str, key: &str| {
        let mut get = member(&["herd", "get", herd, key]);
        let out = get.env("HERDR_PANE_ID", pane).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
        (text(&out.stdout), text(&out.stderr), out.status.code())
    };

    for member in &members {
        let set = get(member, "w1:p-lead", "alpha", "repo");
        assert_eq!(set, ("\"/r\"\n".into(), String::new(), Some(0)));
        let unset = get(member, "w1:p-lead", "alpha", "workspace");
        let not_set = "workspace is not set in alpha\n";
        assert_eq!(unset, (String::new(), not_set.into(), Some(1)));
        let other = get(member, "w1:p-lead", "beta", "repo");
        let refusal = "loopherd herd: lead-alpha-laptop's broker refused herd get: herd beta \
                       isn't lead-alpha-laptop's; lead-alpha-laptop reaches only herd alpha\n";
        assert_eq!(other, (String::new(), refusal.into(), Some(1)));
    }
    if hidden {
        let (out, err, code) = get(&members[0], "w1:p-worker", "alpha", "repo");
        assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
        let why = "a sandboxed member can't read this machine's token for it";
        assert!(err.contains(why), "{err}");
    }

    drop(served);
    let outside = laptop.run_loopherd(&["herd", "get", "alpha", "repo"], "");
    assert_eq!(
        (outside.0.as_str(), outside.2),
        ("", Some(1)),
        "{outside:?}"
    );
    for member in &members {
        assert_eq!(get(member, "w1:p-lead", "alpha", "repo"), outside);
    }
}

#[cfg(unix)] // no sandbox hides the token on Windows
#[test]
fn a_member_that_cant_read_the_token_reads_the_last_synced_herds_and_sends_nothing() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    report(&desktop, "done", "PR #8 is up");
    let said = |command: &mut Command| {
        let out = command.stdin(Stdio::null()).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
        (text(&out.stdout), text(&out.stderr), out.status.code())
    };

    for member in hidden_from_members(&laptop) {
        let hidden = "a sandboxed member can't read this machine's token for it";
        for (args, shown) in [
            // Twice, since what a member reads stays unread.
            (&["reports"][..], "PR #7 is up"),
            (&["reports"], "PR #7 is up"),
            (&["reports", "--all"], "PR #7 is up"),
            (&["herds"], "alpha"),
            (&["status"], "lh-1"),
            (&["stats"], "alpha"),
        ] {
            let (out, err, code) = said(&mut member(args));
            assert_eq!(code, Some(0), "{args:?}: {out}{err}");
            assert!(out.contains(shown), "{args:?}: {out}{err}");
            assert!(!out.contains("PR #8"), "{args:?}: {out}");
            let line = "showing the herds as last synced 20";
            assert_eq!(err.matches(line).count(), 1, "{args:?}: {err}");
            assert!(err.contains(hidden), "{args:?}: {err}");
        }
        for args in [
            &["tell", "lh-1", "rebase"][..],
            &["feed", "alpha"],
            &["pause", "alpha"],
            &["herd", "get", "alpha", "queue.max"],
            &["watch", "--timeout", "1"],
        ] {
            let (out, err, code) = said(&mut member(args));
            assert_eq!(code, Some(1), "{args:?}: {out}{err}");
            assert!(
                err.contains(&format!("can't reach {url}: ")),
                "{args:?}: {err}"
            );
            assert!(err.contains(hidden), "{args:?}: {err}");
            assert!(!err.contains("os error"), "{args:?}: {err}");
        }
        let (out, _, _) = said(&mut member(&["doctor", "--json"]));
        let checks: Value = serde_json::from_str(&out).unwrap();
        let check = check_named(&checks, "authority");
        assert_eq!(check["status"], "warning", "{check}");
        assert_eq!(check["fix"], "run loopherd doctor from your own shell");
    }
}

#[cfg(unix)] // no sandbox hides the token on Windows
#[test]
fn a_member_that_cant_read_the_token_of_a_machine_that_never_synced_is_told_so() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    // As a join that couldn't reach the herds leaves it.
    std::fs::remove_dir_all(laptop.state().join("authority")).unwrap();

    for member in hidden_from_members(&laptop) {
        let out = member(&["reports"]).output().unwrap();

        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(
            err.contains("this machine hasn't synced its herds yet; start `loopherd host` here"),
            "{err}"
        );
        assert!(err.contains("a sandboxed member can't read"), "{err}");
    }
}

fn check_named<'a>(checks: &'a Value, name: &str) -> &'a Value {
    let mut all = checks["checks"].as_array().unwrap().iter();
    all.find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {checks}"))
}

/// Keeps `laptop`'s token in `client.json`, as a `join` did before the token had its own file.
#[cfg(unix)] // only tests of a hidden token use it
fn paired_by_an_older_loopherd(laptop: &Machine) {
    let authority = laptop.config().join("authority");
    let token = read_json(&authority.join("private/token.json"));
    let mut client = read_json(&authority.join("client.json"));
    client["token"] = token["token"].clone();
    std::fs::write(authority.join("client.json"), client.to_string()).unwrap();
    std::fs::remove_dir_all(authority.join("private")).unwrap();
}

#[cfg(unix)] // no sandbox hides the token on Windows, so doctor has nothing to replace
#[test]
fn a_laptop_paired_with_its_token_in_client_json_works_until_doctors_steps_replace_it() {
    doctors_steps_replace_the_token_of("dana");
}

#[cfg(unix)] // no sandbox hides the token on Windows, so doctor has nothing to replace
#[test]
fn doctors_steps_replace_the_token_of_a_laptop_that_isnt_the_first_owners() {
    doctors_steps_replace_the_token_of("bob");
}

/// Pairs a laptop of `person`'s as an older loopherd did, then follows doctor's steps on it.
#[cfg(unix)] // only tests of a hidden token use it
fn doctors_steps_replace_the_token_of(person: &str) {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    joined_with(&desktop, &laptop, &url, true, &["pair", "--person", person]);
    status_once(&laptop, "working");
    let doctor = || {
        let (out, err, _) = laptop.run_loopherd(&["doctor", "--json"], "");
        serde_json::from_str::<Value>(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"))
    };
    let warned = |checks: &Value| {
        let mut all = checks["checks"].as_array().unwrap().iter();
        all.any(|check| check["name"] == "authority token")
    };
    assert!(!warned(&doctor()));
    paired_by_an_older_loopherd(&laptop);

    let (out, err, code) = laptop.run_loopherd(&["reports"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("PR #7 is up") && err.is_empty(), "{out}{err}");
    let checks = doctor();
    let check = check_named(&checks, "authority token");
    assert_eq!(check["status"], "warning");
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("sandboxed members could read it"),
        "{check}"
    );
    assert_eq!(
        check["fix"],
        "replace it: quit each sandboxed member's Claude and run loopherd revive --name <name>, \
         so its sandbox hides the new one, then on the authority run loopherd authority devices to \
         see whose laptop is, loopherd authority revoke laptop and loopherd authority pair \
         --person <that person>, here run the join command that prints with --device laptop, and \
         restart loopherd host"
    );

    let (devices, _, _) = desktop.run(&["devices"], "");
    let listed = devices.lines().find(|l| l.starts_with("laptop ")).unwrap();
    let whose = listed.split_whitespace().nth(1).unwrap();
    assert_eq!(whose, person);
    let (_, err, code) = desktop.run(&["revoke", "laptop"], "");
    assert_eq!(code, Some(0), "{err}");
    joined_with(&desktop, &laptop, &url, true, &["pair", "--person", whose]);

    assert!(!warned(&doctor()));
    let client = read_json(&laptop.config().join("authority/client.json"));
    assert_eq!(client.get("token"), None, "{client}");
    let (_, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!((err.as_str(), code), ("", Some(0)));
}

#[test]
fn a_token_kept_for_another_pairing_is_sent_nowhere() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    let file = laptop.config().join("authority/private/token.json");
    let mut kept = read_json(&file);
    kept["url"] = "https://other.lan:7443".into();
    std::fs::write(&file, kept.to_string()).unwrap();

    let (_, err, code) = laptop.run_loopherd(&["herds"], "");

    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("holds laptop's token for https://other.lan:7443, but this machine is paired")
            && err.contains("pair again"),
        "{err}"
    );
}

#[test]
fn a_joined_laptops_herds_shows_its_own_max_for_a_herd() {
    let desktop = desktop_with_a_herd();
    std::fs::write(
        desktop.config().join("herds/alpha.toml"),
        "repo = \"/r\"\n[template.pr]\nparams = [\"n\"]\nprompt = \"go\"\n\
         [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 1\n",
    )
    .unwrap();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    once_published(&laptop, &["alpha"]);
    let config = laptop.config().join("config.toml");
    let joined = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{joined}[max]\nalpha = 3\n")).unwrap();

    let (out, err, code) = laptop.run_loopherd(&["herds"], "");

    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("(template pr, max 1,"), "{out}");
    assert!(out.contains("\n  max: 3 (this host)\n"), "{out}");
}

/// A desktop whose herd `alpha` records `acme` and has a prompt writing `{gh_account}`.
fn desktop_whose_prompt_names_its_account() -> Machine {
    let desktop = desktop_with_a_herd();
    std::fs::write(
        desktop.config().join("herds/alpha.toml"),
        "repo = \"/r\"\ngh_account = \"acme\"\n\
         [template.pr]\nparams = []\nprompt = \"push as {gh_account}\"\n",
    )
    .unwrap();
    desktop
}

/// A laptop joined to `desktop` at `url` that acts as `lapuser` in herd `alpha`.
fn laptop_acting_as_lapuser(desktop: &Machine, url: &str) -> Machine {
    let laptop = Machine::new();
    join_from(&laptop, desktop, url);
    once_published(&laptop, &["alpha"]);
    let config = laptop.config().join("config.toml");
    let joined = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{joined}[gh_accounts]\nalpha = \"lapuser\"\n"),
    )
    .unwrap();
    laptop
}

#[test]
fn a_joined_laptops_herds_shows_the_account_it_acts_as_or_says_why_it_cant() {
    let desktop = desktop_whose_prompt_names_its_account();
    let (_served, url) = serve(&desktop);
    let laptop = laptop_acting_as_lapuser(&desktop, &url);

    let (out, err, code) = laptop.run_loopherd(&["herds"], "");

    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("\n  gh account: lapuser (this host)\n"),
        "{out}"
    );
    assert!(!err.contains("aren't shown"), "{err}");

    let without_a_home = laptop
        .loopherd(&["herds"])
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .output()
        .unwrap();

    let out = String::from_utf8_lossy(&without_a_home.stdout);
    let err = String::from_utf8_lossy(&without_a_home.stderr);
    assert_eq!(without_a_home.status.code(), Some(0), "{out}{err}");
    assert!(out.contains("alpha"), "{out}");
    assert!(!out.contains("gh account:"), "{out}");
    let warning = "loopherd herds: warning: this machine's gh accounts and maxes aren't shown: ";
    assert_eq!(err.matches(warning).count(), 1, "{err}");
}

#[test]
fn a_joined_laptops_doctor_checks_the_account_of_the_authoritys_herd() {
    let desktop = desktop_whose_prompt_names_its_account();
    let (_served, url) = serve(&desktop);
    let laptop = laptop_acting_as_lapuser(&desktop, &url);
    fakes::executable(&laptop.bin().join("gh"), "#!/bin/sh\nexit 1\n");
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!(code, Some(0), "{out}{err}");

    let (out, err, _) = laptop.run_loopherd(&["doctor", "--json"], "");

    let checks: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    let account = (checks["checks"].as_array().unwrap().iter())
        .find(|check| check["name"] == "herd alpha gh account")
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(
        account["detail"],
        "lapuser isn't logged in to gh on laptop; run gh auth login, \
         or set [gh_accounts] alpha in config.toml",
        "{account}"
    );
}

#[test]
fn a_joined_laptop_reads_the_desktops_herds_live() {
    let desktop = desktop_with_a_herd();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);

    let json = status_once(&laptop, "working");
    assert_eq!(json["herds"][0]["name"], "alpha");
    assert_eq!(json["herds"][0]["members"][0]["name"], "lh-1");

    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.starts_with("alpha  followed from 127.0.0.1  repo /r"),
        "{out}"
    );
    assert!(out.contains("\n  shepherd shepherd\n"), "{out}");

    let (out, err, code) = laptop.run_loopherd(&["reports"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(
        out.contains("lh-1 done") && out.contains("PR #7 is up"),
        "{out}"
    );
    assert_eq!(
        laptop.run_loopherd(&["reports"], ""),
        (String::new(), String::new(), Some(0))
    );

    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!(code, Some(2), "{out}{err}");
    report(&desktop, "question", "which base?");
    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "30"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(
        out.contains("lh-1 question") && out.contains("which base?"),
        "{out}"
    );
    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!(code, Some(2), "{out}{err}");

    let desktops_cursors = [
        "reports/.cursor",
        "reports/.watch-cursor",
        "reports/.done-cursor",
    ];
    for cursor in desktops_cursors {
        assert!(!desktop.state().join(cursor).exists(), "{cursor}");
    }
    let cursors = laptop.state().join("authority/cursors");
    let pins: Vec<_> = std::fs::read_dir(&cursors).unwrap().collect();
    assert_eq!(pins.len(), 1);
    assert!(pins[0].as_ref().unwrap().path().join("alpha").is_file());
}

#[test]
fn a_joined_laptop_refuses_the_hosts_commands_runs_its_hooks_and_checks_the_authority() {
    let desktop = desktop_with_a_herd();
    let laptop = Machine::new();
    let (served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);

    let refused: [&[&str]; 5] = [
        &["restart", "lh-1"],
        &["herd", "set", "alpha", "repo", "/x"],
        &["herd", "unset", "alpha", "max"],
        &["herd", "upgrade", "alpha"],
        &["herd", "remove", "alpha"],
    ];
    for args in refused {
        let (out, err, code) = laptop.run_loopherd(args, "");
        let name = match args[0] {
            "herd" => format!("herd {}", args[1]),
            other => other.to_string(),
        };
        let said = format!(
            "loopherd {name}: `{name}` runs on the herd's host; this machine is joined to {url} (D277)\n"
        );
        assert_eq!(
            (out.as_str(), err.as_str(), code),
            ("", said.as_str(), Some(1)),
            "{args:?}"
        );
    }
    status_once(&laptop, "working");
    // Synced, so the desktop's lh-1 is known here as another host's.
    let (_, err, code) = laptop.run_loopherd(&["status"], "");
    assert_eq!(code, Some(0), "{err}");
    for verb in ["retire", "release"] {
        let (out, err, code) = laptop.run_loopherd(&[verb, "lh-1"], "");
        assert_eq!((out.as_str(), code), ("", Some(1)), "{verb}: {err}");
        assert!(
            err.ends_with("lh-1 runs on 127.0.0.1; run it there\n"),
            "{verb}: {err}"
        );
    }
    // A lead starts here from the herd file the fold holds (D369).
    let (out, err, code) = laptop.run_loopherd(&["lead", "alpha"], "");
    assert_eq!(
        (out.as_str(), err.as_str(), code),
        ("", "loopherd lead: herd: alpha has no [lead]\n", Some(1))
    );
    assert!(desktop.config().join("herds/alpha.toml").is_file());
    let (out, err, code) = laptop.run_loopherd(&["shepherd", "claim", "--split", "alpha"], "");
    let said = format!(
        "loopherd shepherd claim: `shepherd claim --split` writes herd files, which stay on the \
         herd's host; this machine is joined to {url} (D277)\n"
    );
    assert_eq!(
        (out.as_str(), err.as_str(), code),
        ("", said.as_str(), Some(1))
    );

    let config = laptop.config().join("config.toml");
    let joined = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{joined}context_windw = 5\n")).unwrap();
    let (out, err, code) =
        laptop.run_loopherd(&["herd", "set", "alpha", "stalled_after", "30"], "");
    let refusal = format!(
        "loopherd herd set: `herd set` runs on the herd's host; this machine is joined to {url} (D277)\n"
    );
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.ends_with(&refusal), "{err}");
    assert!(err.contains("context_windw"), "{err}");
    assert!(!laptop.config().join("herds/alpha.toml").exists());
    let ran = laptop.run_loopherd(&["stop-hook"], "{}");
    assert_eq!(ran, (String::new(), String::new(), Some(0)));
    std::fs::write(&config, joined).unwrap();

    for hook in [
        "stop-hook",
        "session-hook",
        "prompt-hook",
        "tool-hook",
        "permission-hook",
    ] {
        let ran = laptop.run_loopherd(&[hook], r#"{"session_id": "s1", "cwd": "/"}"#);
        assert_eq!(ran, (String::new(), String::new(), Some(0)), "{hook}");
    }

    let (out, err, _) = laptop.run_loopherd(&["doctor", "--json"], "");
    let checks: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    let authority = checks["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "authority")
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(authority["status"], "ok", "{authority}");
    assert!(
        authority["detail"].as_str().unwrap().contains(&url),
        "{authority}"
    );

    drop(served);
    let (out, _, code) = laptop.run_loopherd(&["doctor", "--json"], "");
    let checks: Value = serde_json::from_str(&out).unwrap();
    let authority = checks["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "authority")
        .unwrap();
    assert_eq!(authority["status"], "failure", "{authority}");
    assert_ne!(code, Some(0));

    let (out, err, code) = laptop.run_loopherd(&["status"], "");
    assert_eq!(code, Some(1));
    // What it last synced, marked stale.
    let shown =
        "shepherds\n  shepherd  unknown  1 herd\nalpha  followed from 127.0.0.1  stale since ";
    assert!(out.starts_with(shown), "{out}");
    assert!(out.contains("lh-1"), "{out}");
    let unreachable = "loopherd status: list the authority's herds: the authority is unreachable: ";
    assert!(err.starts_with(unreachable), "{err}");
}

#[test]
fn a_joined_laptops_pause_and_resume_run_on_the_desktop_through_serve() {
    let desktop = desktop_with_a_herd();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    once_published(&laptop, &["alpha"]);
    let paused = desktop.state().join("paused/alpha");

    let (out, err, code) = laptop.run_loopherd(&["pause", "alpha", "--reason", "lunch"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.starts_with("alpha now paused"), "{out:?}");
    assert!(paused.exists(), "{out}");

    let (out, err, code) = laptop.run_loopherd(&["resume", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!paused.exists(), "{out}");

    let (out, err, code) = laptop.run_loopherd(&["tell", "nobody", "hi"], "");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains("has no herd member named nobody"), "{err}");
    let (out, err, code) = laptop.run_loopherd(&["feed", "gamma"], "");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains(&format!("{url} has no herd gamma")), "{err}");
}

#[test]
fn a_joined_laptops_herd_get_answers_from_the_desktops_herd_file_not_its_own() {
    let desktop = desktop_with_a_herd();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    once_published(&laptop, &["alpha"]);
    let own_herds = laptop.config().join("herds");
    std::fs::create_dir_all(&own_herds).unwrap();
    std::fs::write(
        own_herds.join("alpha.toml"),
        "repo = \"/laptops\"\nworkspace = \"laptops\"\n",
    )
    .unwrap();

    let got = laptop.run_loopherd(&["herd", "get", "alpha", "repo"], "");
    assert_eq!(got, ("\"/r\"\n".into(), String::new(), Some(0)));

    let unset = laptop.run_loopherd(&["herd", "get", "alpha", "workspace"], "");
    assert_eq!(
        unset,
        (
            String::new(),
            "workspace is not set in alpha\n".into(),
            Some(1)
        )
    );

    let (out, err, code) = laptop.run_loopherd(&["herd", "get", "gamma", "repo"], "");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains(&format!("{url} has no herd gamma")), "{err}");
}

#[test]
fn a_joined_laptops_stats_report_from_the_authoritys_log_not_its_own_files() {
    let desktop = desktop_with_a_herd();
    let ledger = desktop.state().join("ledger.json");
    let mut members = read_json(&ledger);
    members["lh-1"]["retired"] = true.into();
    members["lh-1"]["retired_at"] = "2026-12-17T11:00:00Z".into();
    members["lh-1"]["outcome"] = "merged".into();
    std::fs::write(&ledger, members.to_string()).unwrap();
    let laptop = Machine::new();
    let own = r#"{"pr-9": {"name": "pr-9", "pane_id": "w1:p9", "session_id": "s9",
        "repo": "/laptop/r", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-12-19T00:00:00Z", "herd": "alpha",
        "host": "laptop"}}"#;
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    std::fs::create_dir_all(laptop.state()).unwrap();
    std::fs::write(laptop.state().join("ledger.json"), own).unwrap();

    let start = Instant::now();
    let herds = loop {
        let (out, err, code) = laptop.run_loopherd(&["stats", "--json"], "");
        assert_eq!(code, Some(0), "{out}{err}");
        let herds = serde_json::from_str::<Value>(&out).unwrap()["herds"].clone();
        if herds[0]["retired"][0]["rounds"] == 1 {
            break herds;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{out}{err}");
        std::thread::sleep(Duration::from_millis(100));
    };

    assert_eq!(herds.as_array().unwrap().len(), 1, "{herds}");
    assert_eq!(herds[0]["herd"], "alpha");
    let run = &herds[0]["retired"][0];
    assert_eq!(run["name"], "lh-1");
    assert_eq!(run["first_done_secs"], 10 * 60 * 60);
    assert_eq!(run["merge_wait_secs"], 60 * 60);
    assert_eq!(herds[0]["open"], serde_json::json!([]));

    let (out, err, code) = laptop.run_loopherd(&["stats", "--herd", "gamma"], "");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert_eq!(err, "loopherd stats: no herd gamma\n");
}

#[test]
fn a_joined_laptops_stats_and_herd_get_fail_without_local_data_once_serve_stops() {
    let desktop = desktop_with_a_herd();
    let laptop = Machine::new();
    let (served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    // Both kinds of local data a fallback could print: the synced copy and the laptop's own files.
    status_once(&laptop, "working");
    let own_herds = laptop.config().join("herds");
    std::fs::create_dir_all(&own_herds).unwrap();
    std::fs::write(own_herds.join("alpha.toml"), "repo = \"/laptops\"\n").unwrap();
    let own = r#"{"pr-9": {"name": "pr-9", "pane_id": "w1:p9", "session_id": "s9",
        "repo": "/laptop/r", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-12-19T00:00:00Z", "herd": "alpha",
        "host": "laptop"}}"#;
    std::fs::write(laptop.state().join("ledger.json"), own).unwrap();
    for args in [&["stats"][..], &["herd", "get", "alpha", "repo"]] {
        let (out, err, code) = laptop.run_loopherd(args, "");
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
    }

    drop(served);

    for args in [
        &["stats"][..],
        &["stats", "--json"],
        &["herd", "get", "alpha", "repo"],
    ] {
        let (out, err, code) = laptop.run_loopherd(args, "");
        assert_eq!((out.as_str(), code), ("", Some(1)), "{args:?}: {err}");
        let unreachable = format!(
            "loopherd {}: list the authority's herds: the authority is unreachable: ",
            args[0]
        );
        assert!(err.starts_with(&unreachable), "{args:?}: {err}");
        for local in ["/r", "/laptops", "lh-1", "pr-9"] {
            assert!(!err.contains(local), "{args:?}: {err}");
        }
    }
}

/// The desktop's ledger record of `name` once `holds` is true of it, within twenty seconds.
fn desktop_record_once(desktop: &Machine, name: &str, holds: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        // Read again on a miss: serve replaces the file, which Windows may refuse mid-rename.
        let text = std::fs::read_to_string(desktop.state().join("ledger.json"));
        let ledger: Value = text
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if holds(&ledger[name]) {
            return ledger[name].clone();
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{ledger}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_laptop_retires_its_own_worker_and_the_desktop_shows_it_once_loopherd_host_sends_it() {
    let desktop = desktop_with_a_herd();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    let worker = r#"{"pr-7": {"name": "pr-7", "pane_id": "w1:p1", "session_id": "s7",
        "repo": "/laptop/r", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-12-19T00:00:00Z", "herd": "alpha",
        "host": "laptop"}}"#;
    std::fs::create_dir_all(laptop.state()).unwrap();
    std::fs::write(laptop.state().join("ledger.json"), worker).unwrap();
    fakes::executable(
        &laptop.bin().join("herdr"),
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"status server\") echo '{\"status\": \"running\"}' ;;\n  \"agent list\") echo '{\"result\": {\"agents\": []}}' ;;\n  *) exit 1 ;;\nesac\n",
    );
    let hosting = laptop
        .loopherd(&["host"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _hosting = Served(hosting);
    desktop_record_once(&desktop, "pr-7", |r| r["host"] == "laptop");

    let (out, err, code) = laptop.run_loopherd(&["retire", "pr-7"], "");
    assert_eq!(code, Some(0), "{out}{err}");

    let record = desktop_record_once(&desktop, "pr-7", |r| r["retired"] == true);
    assert_eq!(record["host"], "laptop");
}

#[test]
fn a_joined_machines_tell_is_addressed_to_the_host_the_members_record_names() {
    let desktop = desktop_with_a_herd();
    let worker = r#"{"pr-7": {"name": "pr-7", "pane_id": "w1:p1", "session_id": "s7",
        "repo": "/tower/r", "worktree": null, "workspace": "w1", "prompt": null,
        "prompt_sent": true, "created": "2026-12-19T00:00:00Z", "herd": "alpha",
        "host": "tower"}}"#;
    std::fs::create_dir_all(desktop.state()).unwrap();
    std::fs::write(desktop.state().join("ledger.json"), worker).unwrap();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    status_showing(&laptop, "name", "pr-7");

    let (out, err, code) = laptop.run_loopherd(&["tell", "pr-7", "rebase"], "");

    assert_eq!(code, Some(2), "{out}{err}");
    assert_eq!(err, "refused: host tower is not connected\n");
}

/// `laptop` sharing herd `alpha` on `desktop`'s `serve` as `alices`, its `loopherd host` running.
fn hosting_on(laptop: &Machine, desktop: &Machine, url: &str) -> Served {
    join_to_share(laptop, desktop, url);
    let hosting = start_hosting(laptop);
    share(laptop, "alpha");
    hosting
}

/// Shares `herd` of `machine`'s once its `loopherd host` is up; returns what that printed.
fn share(machine: &Machine, herd: &str) -> String {
    let start = Instant::now();
    loop {
        let (out, err, code) = machine.run_loopherd(&["herd", "share", herd, "--yes"], "");
        if code == Some(0) {
            return out;
        }
        let starting = err.contains("no `loopherd host` runs") || err.contains("restart it");
        assert!(starting, "{out}{err}");
        assert!(start.elapsed() < Duration::from_secs(20), "{out}{err}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Joins `laptop` as `alices` to `desktop`'s `serve` at `url`, sharing nothing yet.
fn join_to_share(laptop: &Machine, desktop: &Machine, url: &str) {
    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    let pin = pin_in(&said);
    let (said, err, code) = laptop.run(
        &["join", url, "--host", "--device", "alices", "--pin", &pin],
        &format!("{}\n", code_in(&said)),
    );
    assert_eq!(code, Some(0), "{said}{err}");
    assert!(said.contains("`loopherd herd share <herd>`"), "{said}");
}

fn start_hosting(laptop: &Machine) -> Served {
    let hosting = laptop
        .loopherd(&["host"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Served(hosting)
}

/// Defines `herd` on `machine`, with no member.
fn define(machine: &Machine, herd: &str) {
    let file = machine.config().join(format!("herds/{herd}.toml"));
    std::fs::write(file, "repo = \"/r\"\n").unwrap();
}

fn log_of(desktop: &Machine, herd: &str) -> PathBuf {
    desktop
        .state()
        .join(format!("authority/log/{herd}.journal"))
}

/// Waits until `desktop`'s log of `herd` holds `text`, within ten seconds.
#[cfg(unix)]
fn once_logged(desktop: &Machine, herd: &str, text: &str) {
    let start = Instant::now();
    while !std::fs::read_to_string(log_of(desktop, herd)).is_ok_and(|log| log.contains(text)) {
        assert!(start.elapsed() < Duration::from_secs(10), "no {text}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn config_of(machine: &Machine) -> String {
    std::fs::read_to_string(machine.config().join("config.toml")).unwrap()
}

/// A `loopherd host` of `machine`'s whose stderr goes to the file returned, once that says `line`.
fn hosting_until(machine: &Machine, line: &str) -> (Served, String) {
    let file = machine.0.path().join("host.out");
    let out = std::fs::File::create(&file).unwrap();
    let hosting = machine
        .loopherd(&["host"])
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();
    let hosting = Served(hosting);
    let start = Instant::now();
    loop {
        let said = std::fs::read_to_string(&file).unwrap();
        if said.contains(line) {
            return (hosting, said);
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{said}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn herd_share_publishes_one_herd_of_a_running_machine_and_no_other() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    define(&laptop, "beta");
    join_to_share(&laptop, &desktop, &url);
    let before = config_of(&laptop);
    let ledger = std::fs::read(laptop.state().join("ledger.json")).unwrap();

    let (out, err, code) = laptop.run_loopherd(&["herd", "share", "alpha", "--yes"], "");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains("no `loopherd host` runs here"), "{err}");
    let (_hosting, _) = hosting_until(&laptop, &url);
    let (second, err, code) = laptop.run_loopherd(&["host"], "");
    assert_eq!((second.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains("another loopherd host"), "{err}");
    let in_a_members_pane = laptop
        .loopherd(&["herd", "share", "alpha", "--yes"])
        .env("HERDR_PANE_ID", "w1:p1")
        .env_remove("HERDR_SOCKET_PATH")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&in_a_members_pane.stderr);
    assert!(err.contains("sharing a herd is the human's"), "{err}");
    let (out, err, code) = laptop.run_loopherd(&["herd", "share", "alpha"], "");
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("No command undoes this yet"), "{out}");
    assert!(err.contains("--yes"), "{err}");
    let (events, err, code) = laptop.run_loopherd(&["herd", "share", "alpha", "--dry-run"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(
        events
            .lines()
            .any(|line| line.contains("ledger.member_set"))
    );
    assert_eq!(config_of(&laptop), before);
    assert!(!log_of(&desktop, "alpha").exists());

    let said = share(&laptop, "alpha");
    assert!(said.contains(&format!("shared alpha on {url}")), "{said}");

    let config = config_of(&laptop);
    assert!(config.contains("[shared]\nalpha = \"20"), "{config}");
    let logged = std::fs::read_to_string(log_of(&desktop, "alpha")).unwrap();
    assert!(logged.contains("lh-1"), "{logged}");
    let other = Machine::new();
    join_from(&other, &desktop, &url);
    status_showing(&other, "host", "alices");
    // The running host reads the table again: it now runs the herd's requests.
    once_connected(&other, &["pause", "alpha"]);
    assert!(laptop.state().join("paused/alpha").exists());
    assert!(!log_of(&desktop, "beta").exists());
    assert_eq!(
        std::fs::read(laptop.state().join("ledger.json")).unwrap(),
        ledger
    );
}

#[test]
fn a_shared_herd_is_renamed_and_removed_on_the_authority_too_and_a_new_one_starts_private() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("gamma is shared in its place"), "{out}");
    once_written(&log_of(&desktop, "gamma"), 1);
    let renamed = std::fs::read_to_string(log_of(&desktop, "alpha")).unwrap();
    assert!(renamed.contains("herd.removed"), "{renamed}");
    let config = config_of(&laptop);
    assert!(
        config.contains("\ngamma = \"20") && !config.contains("alpha"),
        "{config}"
    );

    let (out, err, code) = laptop.run_loopherd(&["herd", "remove", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("published gamma's removal"), "{out}");
    let removed = std::fs::read_to_string(log_of(&desktop, "gamma")).unwrap();
    assert!(removed.contains("herd.removed"), "{removed}");
    assert!(
        !config_of(&laptop).contains("gamma"),
        "{}",
        config_of(&laptop)
    );
}

#[test]
fn a_rename_and_a_remove_interrupted_before_they_were_published_finish_when_run_again() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    let file = |herd: &str| laptop.config().join(format!("herds/{herd}.toml"));
    std::fs::rename(file("alpha"), file("gamma")).unwrap();
    let begun = serde_json::json!({"old": "alpha", "new": "gamma", "url": url}).to_string();
    std::fs::write(laptop.state().join("authority/renaming.json"), begun).unwrap();

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let renamed = std::fs::read_to_string(log_of(&desktop, "alpha")).unwrap();
    assert!(renamed.contains("herd.removed"), "{renamed}");
    assert!(config_of(&laptop).contains("\ngamma = \"20"));
    once_written(&log_of(&desktop, "gamma"), 1);

    std::fs::remove_file(file("gamma")).unwrap();
    let (out, err, code) = laptop.run_loopherd(&["herd", "remove", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let removed = std::fs::read_to_string(log_of(&desktop, "gamma")).unwrap();
    assert!(removed.contains("herd.removed"), "{removed}");
    assert!(!config_of(&laptop).contains("gamma"));
}

/// Leaves `laptop` as a kill does that stops the rename of its shared herd
/// `alpha` to `gamma` once the files moved, `prompts` among them.
fn interrupt_rename(laptop: &Machine, url: &str, prompts: &[&str]) {
    let herds = laptop.config().join("herds");
    let pairs = prompts.iter().map(|prompt| {
        let (from, to) = (format!("alpha-{prompt}"), format!("gamma-{prompt}"));
        (herds.join(from), herds.join(to))
    });
    let pairs: Vec<(PathBuf, PathBuf)> = pairs.collect();
    for (from, to) in &pairs {
        std::fs::rename(from, to).unwrap();
    }
    std::fs::rename(herds.join("alpha.toml"), herds.join("gamma.toml")).unwrap();
    let left = serde_json::json!({
        "old": "alpha", "new": "gamma", "prompts": pairs, "definition": "moved",
    });
    std::fs::write(herds.join(".renaming.json"), left.to_string()).unwrap();
    let begun = serde_json::json!({"old": "alpha", "new": "gamma", "url": url});
    let note = laptop.state().join("authority/renaming.json");
    std::fs::write(note, begun.to_string()).unwrap();
}

#[test]
fn a_shared_herds_rename_stopped_before_its_clean_up_is_cleaned_up_when_run_again() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    define(&laptop, "omega");
    let paused = |herd: &str| laptop.state().join("paused").join(herd);
    std::fs::create_dir_all(laptop.state().join("paused")).unwrap();
    for herd in ["alpha", "gamma"] {
        std::fs::write(paused(herd), r#"{"since":"2026-12-01T00:00:00Z"}"#).unwrap();
    }
    interrupt_rename(&laptop, &url, &[]);

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("gamma is shared in its place"), "{out}");
    assert!(!laptop.config().join("herds/.renaming.json").exists());
    assert!(!paused("alpha").exists() && paused("gamma").exists());
    assert!(config_of(&laptop).contains("\ngamma = \"20"));

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "omega", "delta"], "");
    assert_eq!(code, Some(0), "{out}{err}");
}

#[test]
fn a_shared_herds_rename_stopped_before_its_file_was_edited_edits_it_when_run_again() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let herds = laptop.config().join("herds");
    let definition = "repo = \"/r\"\n[lead]\nprompt_file = \"alpha-lead.md\"\n";
    std::fs::write(herds.join("alpha.toml"), definition).unwrap();
    std::fs::write(herds.join("alpha-lead.md"), "lead\n").unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    interrupt_rename(&laptop, &url, &["lead.md"]);

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        std::fs::read_to_string(herds.join("gamma.toml")).unwrap(),
        definition.replace("alpha", "gamma")
    );
    assert!(herds.join("gamma-lead.md").exists());
    assert!(!herds.join(".renaming.json").exists());
    assert!(config_of(&laptop).contains("\ngamma = \"20"));
}

#[test]
fn a_shared_herds_rename_interrupted_under_an_older_loopherd_is_still_finished_first() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    define(&laptop, "omega");
    interrupt_rename(&laptop, &url, &[]);
    let note = laptop.config().join("herds/.renaming.json");
    let old_form = r#"{"old":"alpha","new":"gamma","prompts":[]}"#;
    std::fs::write(&note, old_form).unwrap();
    let before = config_of(&laptop);

    for args in [
        ["remove", "alpha"].as_slice(),
        &["rename", "omega", "delta"],
    ] {
        let (out, err, code) = laptop.run_loopherd(&[&["herd"], args].concat(), "");
        assert_eq!((out.as_str(), code), ("", Some(1)), "{args:?}: {err}");
        let finish = "finish it first: loopherd herd rename alpha gamma";
        assert!(err.contains(finish), "{args:?}: {err}");
    }
    assert_eq!(config_of(&laptop), before);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), old_form);
    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(config_of(&laptop).contains("\ngamma = \"20"));
    assert!(!note.exists());
}

#[test]
fn a_private_herd_written_by_hand_under_an_abandoned_renames_new_name_stays_private() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    // As a kill leaves it before any file moved.
    let herds = laptop.config().join("herds");
    let begun = r#"{"old":"alpha","new":"gamma","prompts":[],"definition":"unmoved"}"#;
    std::fs::write(herds.join(".renaming.json"), begun).unwrap();
    std::fs::remove_file(herds.join("alpha.toml")).unwrap();
    define(&laptop, "gamma");
    let before = config_of(&laptop);

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");

    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains("no herd alpha"), "{err}");
    assert_eq!(config_of(&laptop), before);
    let (out, err, code) = laptop.run_loopherd(&["herd", "remove", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!config_of(&laptop).contains("gamma"));
    assert!(!log_of(&desktop, "gamma").exists());
}

#[test]
fn a_new_herd_starts_private_though_shared_listed_its_name() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    join_to_share(&laptop, &desktop, &url);
    let listed = format!("{}\n[shared]\nold = true\n", config_of(&laptop));
    std::fs::write(laptop.config().join("config.toml"), listed).unwrap();

    let (out, err, code) = init_in_a_repo(&laptop)("old");

    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("took old off [shared]"), "{out}");
    let config = config_of(&laptop);
    assert!(!config.contains("old = true"), "{config}");
}

#[test]
fn a_shared_herd_whose_rename_was_interrupted_is_not_removed_by_its_old_name() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    interrupt_rename(&laptop, &url, &[]);
    let before = config_of(&laptop);

    let (out, err, code) = laptop.run_loopherd(&["herd", "remove", "alpha"], "");

    // Off [shared], `alpha` would leave nothing that can finish the rename.
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    let finish = "finish it first: loopherd herd rename alpha gamma";
    assert!(err.contains(finish), "{err}");
    assert_eq!(config_of(&laptop), before);
    for args in [
        ["rename", "alpha", "gamma"].as_slice(),
        &["remove", "gamma"],
    ] {
        let (out, err, code) = laptop.run_loopherd(&[&["herd"], args].concat(), "");
        assert_eq!(code, Some(0), "{out}{err}");
    }
    assert!(!laptop.config().join("herds/.renaming.json").exists());
}

#[test]
fn renaming_a_shared_herd_whose_file_is_gone_to_a_private_one_shares_nothing() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    define(&laptop, "beta");
    std::fs::remove_file(laptop.config().join("herds/alpha.toml")).unwrap();
    let before = config_of(&laptop);

    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "beta"], "");

    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(err.contains("no herd alpha"), "{err}");
    assert_eq!(config_of(&laptop), before);
    assert!(!log_of(&desktop, "beta").exists());
}

#[test]
fn a_refused_init_or_rename_leaves_a_name_listed_and_one_that_goes_on_takes_it_off() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    join_to_share(&laptop, &desktop, &url);
    let listed = format!("{}\n[shared]\nold = true\n", config_of(&laptop));
    std::fs::write(laptop.config().join("config.toml"), &listed).unwrap();
    let repo = laptop.0.path().join("repo");
    let made = Command::new("git").arg("init").arg(&repo).output().unwrap();
    assert!(made.status.success(), "{made:?}");

    let init = laptop
        .loopherd(&["init", "--herd", "old", "--tracker", "local"])
        .current_dir(&repo)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&init.stderr);
    assert!(
        !init.status.success() && err.contains("no origin remote"),
        "{err}"
    );
    assert_eq!(config_of(&laptop), listed);
    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "old"], "");
    assert_eq!(code, Some(1), "{out}{err}");
    assert_eq!(config_of(&laptop), listed);

    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "old"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("took old off [shared]"), "{out}");
    assert!(!config_of(&laptop).contains("[shared]"));
}

/// `laptop`, which published `alpha` as `alices`, set up as `join --host`
/// did before herds were shared one by one, with a herd `beta` since.
fn set_up_before_sharing(laptop: &Machine, desktop: &Machine, url: &str) -> String {
    drop(hosting_on(laptop, desktop, url));
    define(laptop, "beta");
    let config = format!("host = \"alices\"\n\n[authority]\nurl = {url:?}\n");
    std::fs::write(laptop.config().join("config.toml"), &config).unwrap();
    config
}

#[test]
fn a_host_set_up_before_sharing_shares_what_it_published_and_leaves_the_rest_private() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);

    let (_hosting, said) = hosting_until(&laptop, "sharing herds of this machine's");

    assert!(said.contains("alpha = true"), "{said}");
    assert!(
        said.contains("`loopherd herd share beta` shares it"),
        "{said}"
    );
    let config = config_of(&laptop);
    for line in [
        &format!("authority = {url:?}"),
        "follow = []",
        "[shared]\nalpha = true",
    ] {
        assert!(config.contains(line), "{line:?} isn't in {config}");
    }
    assert!(!log_of(&desktop, "beta").exists());
}

/// What `loopherd host` says while it can't convert `[authority] url`.
const KEEPS_URL: &str = "keeps [authority] url";

/// What a `loopherd host` started by [`hosting_until`] says, once it holds `line`,
/// within the minute a host may take to convert.
fn host_saying(machine: &Machine, line: &str) -> String {
    let start = Instant::now();
    loop {
        let said = std::fs::read_to_string(machine.0.path().join("host.out")).unwrap();
        if said.contains(line) {
            return said;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "{said}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Pauses and resumes alpha on `laptop`, each until `desktop`'s log has it: two
/// changes, so the pass that published the first went on to every other herd.
fn alpha_is_published(laptop: &Machine, desktop: &Machine) {
    for (command, event) in [("pause", "paused.set"), ("resume", "paused.cleared")] {
        let (out, err, code) = laptop.run_loopherd(&[command, "alpha"], "");
        assert_eq!(code, Some(0), "{out}{err}");
        let start = Instant::now();
        while !(std::fs::read_to_string(log_of(desktop, "alpha")).unwrap()).contains(event) {
            assert!(start.elapsed() < Duration::from_secs(20), "no {event}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// `laptop`'s host, whose words these are, converted: it shares alpha alone and
/// says so of beta and gamma, neither of which `desktop` ever heard of.
fn assert_shares_alpha_alone(laptop: &Machine, desktop: &Machine, said: &str) {
    for herd in ["beta", "gamma"] {
        let command = format!("`loopherd herd share {herd}` shares it");
        assert!(said.contains(&command), "{said}");
        assert!(!log_of(desktop, herd).exists(), "{herd} was published");
    }
    let config = config_of(laptop);
    let shared = config.split_once("[shared]\n").unwrap().1;
    assert_eq!(shared.trim(), "alpha = true", "{config}");
}

#[test]
fn a_host_whose_authority_was_down_converts_once_its_back_and_publishes_no_other_herd() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let config = set_up_before_sharing(&laptop, &desktop, &url);
    drop(served);

    let (_hosting, _) = hosting_until(&laptop, KEEPS_URL);
    define(&laptop, "gamma");
    assert_eq!(config_of(&laptop), config);
    // Long enough for more tries.
    std::thread::sleep(Duration::from_secs(12));
    let (_served, _) = serve_on(&desktop, listen_address(&url));

    let said = host_saying(&laptop, "sharing herds of this machine's");
    assert_eq!(said.matches(KEEPS_URL).count(), 1, "{said}");
    assert!(said.contains("keeps trying"), "{said}");
    assert!(
        !said.contains("every herd") && !said.contains("next start"),
        "{said}"
    );
    alpha_is_published(&laptop, &desktop);
    assert_shares_alpha_alone(&laptop, &desktop, &said);
}

#[test]
fn a_host_that_converted_nothing_shares_herd_by_herd_once_its_config_does() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    drop(served);
    let (_hosting, _) = hosting_until(&laptop, KEEPS_URL);

    let config = format!("host = \"alices\"\nauthority = {url:?}\n[shared]\nalpha = true\n");
    std::fs::write(laptop.config().join("config.toml"), &config).unwrap();
    host_saying(&laptop, "sharing herds of this machine's");
    let (_served, _) = serve_on(&desktop, listen_address(&url));
    define(&laptop, "gamma");

    alpha_is_published(&laptop, &desktop);
    assert!(!log_of(&desktop, "beta").exists() && !log_of(&desktop, "gamma").exists());
    assert_eq!(config_of(&laptop), config);
}

#[cfg(unix)]
#[test]
fn a_host_that_cant_write_its_config_publishes_what_it_did_and_no_more_until_it_can() {
    use std::os::unix::fs::PermissionsExt;
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let config = set_up_before_sharing(&laptop, &desktop, &url);
    let writable = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(laptop.config(), mode).unwrap();
    };
    writable(0o555);
    if std::fs::File::create(laptop.config().join("probe")).is_ok() {
        // root writes anywhere
        writable(0o755);
        return;
    }

    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (hosting, _) = hosting_until(&laptop, KEEPS_URL);
        define(&laptop, "gamma");
        alpha_is_published(&laptop, &desktop);
        // Long enough for more tries.
        std::thread::sleep(Duration::from_secs(12));
        let said = host_saying(&laptop, KEEPS_URL);
        assert_eq!(said.matches(KEEPS_URL).count(), 1, "{said}");
        for herd in ["beta", "gamma"] {
            assert!(!log_of(&desktop, herd).exists(), "{herd} was published");
        }

        // Another cause.
        drop(served);
        host_saying(&laptop, "ask which herds it publishes");
        let (served, _) = serve_on(&desktop, listen_address(&url));
        assert_eq!(config_of(&laptop), config);
        writable(0o755);
        let said = host_saying(&laptop, "sharing herds of this machine's");
        alpha_is_published(&laptop, &desktop);
        assert_shares_alpha_alone(&laptop, &desktop, &said);
        drop((hosting, served));
    }));
    writable(0o755);
    ran.unwrap();
}

#[test]
fn before_the_conversion_only_a_published_herds_rename_is_refused_and_it_works_after() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let config = set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    let rename = |old: &str, new: &str| laptop.run_loopherd(&["herd", "rename", old, new], "");

    let (out, err, code) = rename("alpha", "omega");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(
        err.contains("refused: ") && err.contains("start `loopherd host`"),
        "{err}"
    );
    let (_, err, code) = rename("beta", "gamma");
    assert_eq!(code, Some(0), "{err}");
    assert!(!log_of(&desktop, "beta").exists() && !log_of(&desktop, "gamma").exists());

    let address = listen_address(&url).to_string();
    drop(served);
    let (_, err, code) = rename("alpha", "omega");
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("refused: ") && err.contains("can't tell"),
        "{err}"
    );
    assert_eq!(config_of(&laptop), config);
    assert!(laptop.config().join("herds/alpha.toml").exists());

    let (_served, _) = serve_on(&desktop, &address);
    let (_hosting, _) = hosting_until(&laptop, "sharing herds of this machine's");
    let (out, err, code) = rename("alpha", "omega");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(config_of(&laptop).contains("[shared]\nomega = true"));
    once_written(&log_of(&desktop, "omega"), 1);
}

#[test]
fn before_the_conversion_only_a_published_herds_removal_is_refused_and_it_works_after() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    let remove = |herd: &str| laptop.run_loopherd(&["herd", "remove", herd], "");

    let (_, err, code) = remove("beta");
    assert_eq!(code, Some(0), "{err}");
    let (out, err, code) = remove("alpha");
    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(
        err.contains("refused: ") && err.contains("start `loopherd host`"),
        "{err}"
    );
    let address = listen_address(&url).to_string();
    drop(served);
    let (_, err, code) = remove("alpha");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("can't tell"), "{err}");
    assert!(laptop.config().join("herds/alpha.toml").exists());

    let (_served, _) = serve_on(&desktop, &address);
    let (_hosting, _) = hosting_until(&laptop, "sharing herds of this machine's");
    let (out, err, code) = remove("alpha");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(logged(&desktop, "alpha").contains("herd.removed"));
}

#[test]
fn a_published_herds_file_deleted_while_the_authority_is_down_is_removed_there_before_converting() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    drop(served);
    let (_hosting, _) = hosting_until(&laptop, KEEPS_URL);
    std::fs::remove_file(laptop.config().join("herds/alpha.toml")).unwrap();

    let (_served, _) = serve_on(&desktop, listen_address(&url));
    let said = host_saying(&laptop, "one by one");

    assert!(said.contains("published alpha's removal"), "{said}");
    assert!(logged(&desktop, "alpha").contains("herd.removed"));
    assert!(!config_of(&laptop).contains("alpha"));
    // Nothing of it is left to tell.
    let (out, err, code) = laptop.run_loopherd(&["herd", "remove", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
}

#[cfg(unix)]
#[test]
fn a_herd_made_under_a_removed_published_ones_name_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    let file = laptop.config().join("herds/alpha.toml");
    let writable = |mode| {
        std::fs::set_permissions(laptop.config(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    writable(0o555);
    if std::fs::File::create(laptop.config().join("probe")).is_ok() {
        // root writes anywhere
        writable(0o755);
        return;
    }

    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (_hosting, _) = hosting_until(&laptop, "publishing alpha on");
        std::fs::remove_file(&file).unwrap();
        host_saying(&laptop, "published alpha's removal");
        // The same host is still running.
        std::fs::write(&file, "repo = \"/secret-client\"\n").unwrap();
        std::thread::sleep(Duration::from_secs(6));
        writable(0o755);
        let said = host_saying(&laptop, "one by one");
        assert!(said.contains("`loopherd herd share alpha`"), "{said}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!config_of(&laptop).contains("alpha = true"));
        assert!(!logged(&desktop, "alpha").contains("secret-client"));
    }));
    writable(0o755);
    ran.unwrap();
}

/// Deletes published alpha's file by hand under a running host that can't
/// convert, has `cut` break off the publishing of its removal, and makes a new
/// alpha, `at_once` or after the host tried again. Nothing of the new one goes up.
#[cfg(unix)]
fn assert_stays_private_after(cut: std::sync::Arc<Cut>, at_once: bool) {
    use std::os::unix::fs::PermissionsExt;
    let root = TestRoot::new();
    let desktop = Machine::new();
    root.certify(&desktop);
    let (_served, url) = serve(&desktop);
    let url = relay_in_front_of(&desktop, &root, &url, Some(cut.clone()));
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    let file = laptop.config().join("herds/alpha.toml");
    let writable = |mode| {
        std::fs::set_permissions(laptop.config(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    writable(0o555);
    if std::fs::File::create(laptop.config().join("probe")).is_ok() {
        // root writes anywhere
        writable(0o755);
        return;
    }

    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (_hosting, _) = hosting_until(&laptop, "publishing alpha on");
        std::fs::remove_file(&file).unwrap();
        let start = Instant::now();
        while !cut.was_made() {
            assert!(start.elapsed() < Duration::from_secs(30), "never cut");
            std::thread::sleep(Duration::from_millis(10));
        }
        if !at_once {
            std::thread::sleep(Duration::from_secs(12));
        }
        std::fs::write(&file, "repo = \"/secret-client\"\n").unwrap();
        // Long enough for more passes and tries.
        std::thread::sleep(Duration::from_secs(12));
        let log = logged(&desktop, "alpha");
        assert!(log.contains("herd.removed"), "{log}");
        assert!(log.contains("ledger.member_removed"), "{log}");
        assert!(!log.contains("secret-client"), "{log}");
        let begun = laptop.state().join("authority/removing.json");
        let kept = std::fs::read_to_string(&begun).unwrap();
        assert!(kept.contains("alpha"), "{kept}");

        writable(0o755);
        let said = host_saying(&laptop, "one by one");
        assert!(said.contains("`loopherd herd share alpha`"), "{said}");
        let start = Instant::now();
        while begun.exists() {
            assert!(start.elapsed() < Duration::from_secs(20), "it's still kept");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_secs(3));
        assert!(!config_of(&laptop).contains("alpha = true"));
        assert!(!logged(&desktop, "alpha").contains("secret-client"));
    }));
    writable(0o755);
    ran.unwrap();
}

#[cfg(unix)]
#[test]
fn a_herd_made_at_once_after_a_removal_that_failed_midway_stays_private() {
    assert_stays_private_after(Cut::new("ledger.member_removed", false), true);
}

#[cfg(unix)]
#[test]
fn a_herd_made_later_after_a_removal_that_failed_midway_stays_private() {
    assert_stays_private_after(Cut::new("ledger.member_removed", false), false);
}

#[cfg(unix)]
#[test]
fn a_herd_made_at_once_after_a_removal_whose_first_answer_was_lost_stays_private() {
    assert_stays_private_after(Cut::new("herd.removed", true), true);
}

#[cfg(unix)]
#[test]
fn a_herd_made_later_after_a_removal_whose_first_answer_was_lost_stays_private() {
    assert_stays_private_after(Cut::new("herd.removed", true), false);
}

/// The host can't tell this from a lost answer, so it finishes the removal.
#[cfg(unix)]
#[test]
fn a_herd_made_at_once_after_a_removal_that_never_landed_stays_private() {
    assert_stays_private_after(Cut::new("herd.removed", false), true);
}

#[cfg(unix)]
#[test]
fn a_feed_while_a_removal_hasnt_landed_tells_the_authority_nothing_of_the_new_herd() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    root.certify(&desktop);
    let (_served, url) = serve(&desktop);
    let cut = Cut::each("herd.removed");
    let url = relay_in_front_of(&desktop, &root, &url, Some(cut.clone()));
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    let repo = laptop.0.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    fakes::executable(&laptop.bin().join("herdr"), HERDR_THAT_STARTS_WORKERS);
    let file = laptop.config().join("herds/alpha.toml");
    std::fs::remove_file(&file).unwrap();
    // But for what `serve` itself notes of who is connected.
    let told = || {
        let log = logged(&desktop, "alpha");
        let told = log.lines().filter(|line| !line.contains("host.state"));
        told.map(String::from).collect::<Vec<_>>()
    };
    let before = told();
    let feeds = |card: u32| {
        let alpha = format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
             prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\nsource = \"echo {card}\"\n\
             max = 9\n[worker]\nsandbox = \"off\"\n"
        );
        std::fs::write(&file, alpha).unwrap();
        let start = Instant::now();
        let (out, err, code) = laptop.run_loopherd(&["feed", "alpha"], "");
        assert!(out.contains(&format!("added pr-{card}")), "{out}{err}");
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(start.elapsed() < Duration::from_secs(60), "it waited");
    };

    let (hosting, said) = hosting_until(&laptop, KEEPS_URL);
    assert!(cut.was_made(), "{said}");
    feeds(1);
    drop(hosting);
    assert!(laptop.state().join("authority/removing.json").exists());
    // With no host, and beside one that began nothing itself.
    feeds(2);
    let (_hosting, _) = hosting_until(&laptop, KEEPS_URL);
    feeds(3);

    assert_eq!(told(), before);
}

#[test]
fn a_host_that_keeps_trying_converts_once_its_machine_is_paired_again_after_a_revoke() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    let (_, err, code) = desktop.run(&["revoke", "alices"], "");
    assert_eq!(code, Some(0), "{err}");
    let (_hosting, _) = hosting_until(&laptop, KEEPS_URL);

    let (said, code) = pair_again(&laptop, &desktop, &url);
    assert_eq!(code, Some(0), "{said}");

    host_saying(&laptop, "one by one");
    alpha_is_published(&laptop, &desktop);
}

#[cfg(unix)]
#[test]
fn a_host_publishing_on_the_old_form_goes_on_through_a_new_pairing() {
    use std::os::unix::fs::PermissionsExt;
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let config = set_up_before_sharing(&laptop, &desktop, &url);
    let writable = |mode| {
        std::fs::set_permissions(laptop.config(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    writable(0o555);
    if std::fs::File::create(laptop.config().join("probe")).is_ok() {
        // root writes anywhere
        writable(0o755);
        return;
    }

    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (_hosting, _) = hosting_until(&laptop, "publishing alpha on");
        let (_, err, code) = desktop.run(&["revoke", "alices"], "");
        assert_eq!(code, Some(0), "{err}");
        // It keeps the pairing first, and then fails to write config.toml.
        let (said, code) = pair_again(&laptop, &desktop, &url);
        assert!(code == Some(1) && said.contains("config.toml"), "{said}");

        alpha_is_published(&laptop, &desktop);
        assert_eq!(config_of(&laptop), config);
        writable(0o755);
        host_saying(&laptop, "one by one");
        alpha_is_published(&laptop, &desktop);
    }));
    writable(0o755);
    ran.unwrap();
}

/// The watch reports members too, so it can't wait for an authority that hangs.
#[cfg(unix)]
#[test]
fn before_the_conversion_a_shepherds_watch_ends_in_time_while_the_authority_hangs() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    // Nothing to print, so that the watch waits its time out.
    std::fs::remove_dir_all(laptop.state().join("reports")).unwrap();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    no_agents(&laptop);
    let settings = laptop.claude().join("settings.json");
    let settings = settings.to_str().unwrap();
    let (out, err, code) = laptop.run_loopherd(&["install-hook", "--settings", settings], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let pid = served.0.id().to_string();
    let signal = |s: &str| Command::new("kill").args([s, &pid]).status().unwrap();

    signal("-STOP");
    let start = Instant::now();
    let said = laptop.run_loopherd(&["watch", "--timeout", "3"], "");
    let took = start.elapsed();
    signal("-CONT");

    assert!(took < Duration::from_secs(20), "{took:?}: {said:?}");
}

#[test]
fn a_config_toml_that_is_empty_while_its_rewritten_doesnt_end_the_host() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    drop(served);
    let (mut hosting, _) = hosting_until(&laptop, KEEPS_URL);
    let file = laptop.config().join("config.toml");

    for half in ["", "host = \"alices\"\n"] {
        std::fs::write(&file, half).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    }
    let joined = format!("host = \"alices\"\nauthority = {url:?}\n[shared]\nalpha = true\n");
    std::fs::write(&file, joined).unwrap();

    host_saying(&laptop, "sharing herds of this machine's");
    assert_eq!(hosting.0.try_wait().unwrap(), None);
}

#[cfg(unix)]
#[test]
fn a_host_on_the_old_form_keeps_only_published_herds_grants_and_they_hold_past_the_conversion() {
    use std::os::unix::fs::PermissionsExt;
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    retire_all(&laptop);
    let repo = laptop.0.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let alpha = format!(
        "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
         prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\nsource = \"echo 1\"\n\
         max = 2\n[worker]\nsandbox = \"off\"\n"
    );
    std::fs::write(laptop.config().join("herds/alpha.toml"), alpha).unwrap();
    fakes::executable(&laptop.bin().join("herdr"), HERDR_THAT_STARTS_WORKERS);
    // Granted to another machine, and one asks for a name a private herd's member has.
    drop(served);
    let now = humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string();
    let granted =
        |host: &str, card: &str| serde_json::json!({"card": card, "host": host, "at": now});
    let mut reservation = granted("tower", "1");
    reservation["kind"] = "reservation".into();
    reservation["member"] = "pr-1".into();
    logged_unserved(&desktop, "alices:reserved-1", reservation);
    let asked = serde_json::json!({
        "kind": "request", "verb": "reserve", "member": "secret-7", "card": "7",
        "actor": {"device": "phone"},
    });
    logged_unserved(&desktop, "phone-1", asked);
    // As a host on the old form keeps its place, so that it reads on from there.
    let places = laptop.state().join("authority/host");
    let places = std::fs::read_dir(places).unwrap().next().unwrap().unwrap();
    let place = places.path().join("alpha.json");
    std::fs::write(place, r#"{"cursor": 1, "unsent": {}}"#).unwrap();
    // What a host that kept every herd's names left.
    let mut secret = granted("alices", "7");
    secret["taken"] = true.into();
    secret["unpublished"] = true.into();
    let grants = laptop.state().join("authority/grants.json");
    let kept = serde_json::json!({"url": url, "herds": {"beta": {"secret-7": secret}}});
    std::fs::write(&grants, kept.to_string()).unwrap();
    let (served, _) = serve_on(&desktop, listen_address(&url));
    let writable = |mode| {
        std::fs::set_permissions(laptop.config(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    writable(0o555);
    if std::fs::File::create(laptop.config().join("probe")).is_ok() {
        // root writes anywhere
        writable(0o755);
        return;
    }
    let kept_once = |holds: &dyn Fn(&Value) -> bool| {
        let start = Instant::now();
        loop {
            let kept = read_json(&grants);
            if holds(&kept) {
                return kept;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{kept}\n{}",
                logged(&desktop, "alpha")
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let feed_skips = || {
        let (out, err, _) = laptop.run_loopherd(&["feed", "alpha"], "");
        assert!(
            out.contains("skipped pr-1: reserved by tower"),
            "{out}{err}"
        );
        assert!(out.contains(" 0 added,"), "{out}{err}");
    };

    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (_hosting, _) = hosting_until(&laptop, "publishing alpha on");
        let kept = kept_once(&|kept| kept["herds"]["alpha"]["secret-7"]["host"] == "phone");
        assert_eq!(kept["herds"]["alpha"]["pr-1"]["host"], "tower", "{kept}");
        assert_eq!(kept["herds"].as_object().unwrap().len(), 1, "{kept}");
        feed_skips();

        writable(0o755);
        host_saying(&laptop, "sharing herds of this machine's");
        feed_skips();
        alpha_is_published(&laptop, &desktop);
        let kept = kept_once(&|kept| kept["unsure"].is_null());
        assert_eq!(kept["herds"]["alpha"]["pr-1"]["host"], "tower", "{kept}");
        // By this machine's own records alone, too.
        drop(served);
        feed_skips();
    }));
    writable(0o755);
    ran.unwrap();
    let log = logged(&desktop, "alpha");
    assert!(log.contains("reserved secret-7 for phone"), "{log}");
    assert!(!log.contains("beta"), "{log}");
    assert!(!log_of(&desktop, "beta").exists());
}

/// What `desktop`'s log of `herd` holds.
fn logged(desktop: &Machine, herd: &str) -> String {
    std::fs::read_to_string(log_of(desktop, herd)).unwrap()
}

/// Pairs `laptop` with `desktop` as `alices` anew; returns what the join said and its exit code.
fn pair_again(laptop: &Machine, desktop: &Machine, url: &str) -> (String, Option<i32>) {
    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    let (pin, typed) = (pin_in(&said), format!("{}\n", code_in(&said)));
    let args = ["join", url, "--device", "alices", "--pin", &pin];
    let (out, err, code) = laptop.run(&args, &typed);
    (format!("{out}{err}"), code)
}

/// Retires `machine`'s one member, whose tab is gone.
fn retire_all(machine: &Machine) {
    let ledger = machine.state().join("ledger.json");
    let retired = std::fs::read_to_string(&ledger).unwrap();
    let retired = retired.replacen("\"herd\"", "\"retired\": true, \"herd\"", 1);
    std::fs::write(&ledger, retired).unwrap();
    no_agents(machine);
}

/// Makes `machine`'s herdr one with no agent running.
fn no_agents(machine: &Machine) {
    fakes::executable(
        &machine.bin().join("herdr"),
        "#!/bin/sh\necho '{\"result\": {\"agents\": [], \"panes\": [], \"tabs\": [], \"workspaces\": []}}'\n",
    );
}

const HERDR_THAT_STARTS_WORKERS: &str = r#"#!/bin/sh
case "$1 $2" in
  "status server") echo '{"status": "running", "socket": "/run/desk/herdr.sock"}' ;;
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

#[test]
fn before_the_conversion_a_never_published_herds_feed_starts_its_worker_and_tells_nobody() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);
    let repo = laptop.0.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo = repo.display().to_string().replace('\\', "/");
    let beta = format!(
        "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
         prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\nsource = \"echo 1\"\n\
         max = 2\n[worker]\nsandbox = \"off\"\n"
    );
    std::fs::write(laptop.config().join("herds/beta.toml"), beta).unwrap();
    fakes::executable(&laptop.bin().join("herdr"), HERDR_THAT_STARTS_WORKERS);

    let (out, err, code) = laptop.run_loopherd(&["feed", "beta"], "");

    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("added pr-1"), "{out}{err}");
    assert!(!log_of(&desktop, "beta").exists());
}

#[test]
fn a_host_on_a_remote_authority_lists_its_people_and_names_a_keeper_by_their_id_even_once_its_down()
{
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let (_, err, code) = desktop.run(&["pair", "--person", "alice"], "");
    assert_eq!(code, Some(0), "{err}");
    let laptop = desktop_with_a_herd();
    drop(hosting_on(&laptop, &desktop, &url));
    let devices = read_json(&desktop.config().join("authority/devices.json"));
    let id = |name: &str| {
        let people = devices["people"].as_array().unwrap();
        let person = people.iter().find(|p| p["name"] == name).unwrap();
        person["id"].as_str().unwrap().to_string()
    };
    let (dana, alice) = (id("dana"), id("alice"));
    std::fs::write(
        laptop.config().join("herds/alpha.toml"),
        format!("repo = \"/r\"\nkeeper = {alice:?}\n"),
    )
    .unwrap();

    let listed = format!("{dana}  dana  owner\n{alice}  alice  operator\n");
    let (said, err, code) = laptop.run(&["people"], "");
    assert_eq!((said.as_str(), err.as_str()), (listed.as_str(), ""));
    assert_eq!(code, Some(0));
    let (herds, _, _) = laptop.run_loopherd(&["herds"], "");
    assert!(herds.contains("\n  keeper alice"), "{herds}");

    drop(served);

    let (said, err, code) = laptop.run(&["people"], "");
    assert_eq!((said, code), (listed, Some(0)));
    assert!(
        err.starts_with("loopherd authority: showing the people last read from ")
            && err.contains("the authority is unreachable"),
        "{err}"
    );
    let (herds, _, _) = laptop.run_loopherd(&["herds"], "");
    assert!(herds.contains("\n  keeper alice"), "{herds}");
}

#[test]
fn a_herd_a_laptop_hosts_on_the_desktops_serve_reads_as_on_the_laptop_and_starts_nothing_elsewhere()
{
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    let other = Machine::new();
    join_from(&other, &desktop, &url);
    let json = status_showing(&other, "host", "alices");
    assert_eq!(json["strays"]["count"], 0, "{json}");

    for args in [
        &["feed", "alpha"][..],
        &["add", "alpha", "pr", "7"],
        &["lead", "alpha"],
    ] {
        let (out, err, code) = other.run_loopherd(args, "");
        assert_eq!(code, Some(2), "{args:?}: {out}{err}");
        assert_eq!(
            err, "alpha is hosted on alices; its members run there\n",
            "{args:?}"
        );
    }

    once_connected(&other, &["pause", "alpha"]);
    assert!(laptop.state().join("paused").exists());
}

/// Runs `args` on `machine` until it isn't refused for a host that isn't
/// connected, within ten seconds, and expects it to succeed.
fn once_connected(machine: &Machine, args: &[&str]) {
    let start = Instant::now();
    loop {
        let (out, err, code) = machine.run_loopherd(args, "");
        let refused = format!("{out}{err}").contains("is not connected");
        if !refused || start.elapsed() > Duration::from_secs(10) {
            assert_eq!(code, Some(0), "{args:?}: {out}{err}");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Returns once `machine` sees each of `herds` on its authority, within ten seconds:
/// `serve` answers before it has published its herds, and a watch reads only
/// those published when it starts.
/// A herd's members, mailboxes and panes follow as later events: a test that
/// reads those waits with [`status_once`], as a member's pane state comes last.
fn once_published(machine: &Machine, herds: &[&str]) {
    let start = Instant::now();
    loop {
        let (out, err, _) = machine.run_loopherd(&["herds"], "");
        let published = |herd: &&str| out.lines().any(|l| l.split(' ').next() == Some(*herd));
        if herds.iter().all(published) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{out}{err}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits until `machine` lists no `herd`.
fn once_gone(machine: &Machine, herd: &str) {
    let start = Instant::now();
    loop {
        let (out, err, _) = machine.run_loopherd(&["herds"], "");
        if !out.lines().any(|l| l.split(' ').next() == Some(herd)) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{out}{err}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `loopherd status` on `machine` once a line of it satisfies `shows`, within ten seconds.
fn status_line(machine: &Machine, shows: impl Fn(&str) -> bool) -> String {
    let start = Instant::now();
    loop {
        let (out, err, _) = machine.run_loopherd(&["status"], "");
        if let Some(line) = out.lines().find(|line| shows(line)) {
            return line.to_string();
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{out}{err}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn while_a_laptop_hosting_a_herd_is_away_its_requests_are_refused_and_each_status_says_so() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let hosting = hosting_on(&laptop, &desktop, &url);
    let other = Machine::new();
    join_from(&other, &desktop, &url);
    status_showing(&other, "host", "alices");
    let hosted = status_line(&desktop, |line| line.starts_with("alpha:"));
    once_connected(&other, &["pause", "alpha"]);

    drop(hosting);
    let away = "on alices, unreachable since 20";
    let on_other = status_line(&other, |line| line.contains(away));
    let on_desktop = status_line(&desktop, |line| line.contains(away));
    let (out, err, code) = other.run_loopherd(&["resume", "alpha"], "");
    let (json, _, _) = other.run_loopherd(&["status", "--json"], "");
    let json: Value = serde_json::from_str(&json).unwrap();
    let paused_while_away = laptop.state().join("paused/alpha").exists();
    let _hosting = start_hosting(&laptop);
    once_connected(&other, &["resume", "alpha"]);
    let back = status_line(&desktop, |line| line == "alpha: hosted on alices");

    assert!(hosted.starts_with("alpha: hosted on alices"), "{hosted}");
    assert!(on_other.trim_start().starts_with("lh-1"), "{on_other}");
    assert!(
        on_desktop.starts_with("alpha: hosted on alices, unreachable since 20"),
        "{on_desktop}"
    );
    assert_eq!(code, Some(2), "{out}{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("refused: host alices is not connected"),
        "{said}"
    );
    let since = &json["herds"][0]["members"][0]["unreachable_since"];
    assert!(since.is_string(), "{json}");
    assert!(paused_while_away);
    assert_eq!(back, "alpha: hosted on alices");
}

/// Stops or continues `process` without ending it, as `signal` names.
#[cfg(unix)]
fn signal(process: &Served, signal: &str) {
    let sent = Command::new("kill")
        .args([signal, &process.0.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "kill {signal}");
}

#[cfg(unix)]
#[test]
fn a_joined_herd_get_says_soon_when_the_herds_host_isnt_answering() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let hosting = hosting_on(&laptop, &desktop, &url);
    let other = Machine::new();
    join_from(&other, &desktop, &url);
    status_showing(&other, "host", "alices");
    let get = ["herd", "get", "alpha", "repo"];
    once_connected(&other, &get);

    signal(&hosting, "-STOP");
    let started = Instant::now();
    let (out, err, code) = other.run_loopherd(&get, "");
    let took = started.elapsed();
    drop(hosting);
    status_line(&other, |line| line.contains("on alices, unreachable since"));
    let stopped = other.run_loopherd(&get, "");

    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert_eq!(
        err,
        "loopherd herd: herd alpha's host isn't answering: nothing from alices in 15s; \
         start `loopherd host` there if it has stopped, or try again later if it is busy \
         with a long request, such as a feed\n"
    );
    assert!(took < Duration::from_secs(60), "{took:?}");
    assert_eq!(
        stopped,
        (
            String::new(),
            "refused: host alices is not connected\n\
             herd alpha's host isn't answering; start `loopherd host` on alices\n"
                .into(),
            Some(2)
        )
    );
}

#[cfg(unix)]
#[test]
fn a_joined_herd_get_behind_a_long_feed_on_serve_gives_up_saying_the_host_may_be_busy() {
    let desktop = desktop_with_a_herd();
    let feeding = desktop.0.path().join("feeding");
    let source = format!("touch '{}'; sleep 30", feeding.display());
    let herd = format!(
        "repo = \"/\"\n[queue]\nsource = {source:?}\ntemplate = \"pr\"\nmax = 1\n\
         [template.pr]\nparams = [\"n\"]\nname = \"pr-{{n}}\"\nprompt = \"go\"\n"
    );
    std::fs::write(desktop.config().join("herds/alpha.toml"), herd).unwrap();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    join_from(&laptop, &desktop, &url);
    once_published(&laptop, &["alpha"]);
    let (_broker, _) = with_lead_of_alpha(&laptop);
    let feed = laptop
        .loopherd(&["feed", "alpha", "--dry-run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _feed = Served(feed);
    let start = Instant::now();
    while !feeding.exists() {
        assert!(start.elapsed() < Duration::from_secs(10), "no feed ran");
        std::thread::sleep(Duration::from_millis(50));
    }

    let get = ["herd", "get", "alpha", "repo"];
    let mut in_lead = laptop.loopherd(&get);
    in_lead.env("HERDR_PANE_ID", "w1:p-lead");
    let in_lead = in_lead
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (out, err, code) = laptop.run_loopherd(&get, "");
    let in_lead = in_lead.wait_with_output().unwrap();

    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert_eq!(
        err,
        format!(
            "loopherd herd: herd alpha's host isn't answering: nothing from {url} in 15s; \
             it may be busy with a long request, such as a feed, so try again later\n"
        )
    );
    assert_eq!(String::from_utf8_lossy(&in_lead.stderr), err);
    assert_eq!((in_lead.stdout.len(), in_lead.status.code()), (0, Some(1)));
}

/// A certificate authority that a test's machines can trust, standing in for the public roots.
struct TestRoot(rcgen::CertifiedIssuer<'static, rcgen::KeyPair>);

impl TestRoot {
    fn new() -> Self {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        TestRoot(rcgen::CertifiedIssuer::self_signed(params, key).unwrap())
    }

    fn trusted_by(&self, machine: &Machine) {
        std::fs::write(machine.roots(), self.0.pem()).unwrap();
    }

    /// A TLS client's config that trusts only this root.
    fn trusting(&self) -> std::sync::Arc<rustls::ClientConfig> {
        use rustls::pki_types::{CertificateDer, pem::PemObject};

        let mut roots = rustls::RootCertStore::empty();
        let trusted = CertificateDer::from_pem_slice(self.0.pem().as_bytes()).unwrap();
        roots.add(trusted).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(tls::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        std::sync::Arc::new(config)
    }

    /// Gives `desktop`'s `serve` a fresh certificate signed by this root, valid only for
    /// 127.0.0.1, the name tests join by, so a check against any other name fails.
    fn certify(&self, desktop: &Machine) {
        self.certify_as(desktop, &["127.0.0.1"]);
    }

    /// Gives `desktop`'s `serve` a fresh certificate for `names` signed by this root.
    fn certify_as(&self, desktop: &Machine, names: &[&str]) {
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let params = rcgen::CertificateParams::new(names).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.0).unwrap();
        let authority = desktop.config().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("cert.pem"), cert.pem()).unwrap();
        std::fs::write(authority.join("key.pem"), key.serialize_pem()).unwrap();
    }
}

/// Pairs `laptop` with `desktop`, passing `pair`'s `--pin` when `pinned`; what `join` said.
fn paired_with(desktop: &Machine, laptop: &Machine, url: &str, pinned: bool) -> String {
    joined_with(desktop, laptop, url, pinned, &["pair"])
}

/// [`paired_with`], with the code that `pair` prints on `desktop`.
fn joined_with(
    desktop: &Machine,
    laptop: &Machine,
    url: &str,
    pinned: bool,
    pair: &[&str],
) -> String {
    joined_as("laptop", desktop, laptop, url, pinned, pair)
}

/// As [`joined_with`], pairing `laptop` as `device`.
fn joined_as(
    device: &str,
    desktop: &Machine,
    laptop: &Machine,
    url: &str,
    pinned: bool,
    pair: &[&str],
) -> String {
    let (said, err, code) = desktop.run(pair, "");
    assert_eq!(code, Some(0), "{err}");
    let pin = pin_in(&said);
    let mut args = vec!["join", url, "--device", device];
    if pinned {
        args.extend(["--pin", &pin]);
    }
    let (said, err, code) = laptop.run(&args, &format!("{}\n", code_in(&said)));
    assert_eq!(code, Some(0), "{said}{err}");
    said
}

/// A TLS server's config with the certificate of `desktop`'s `serve`.
fn certified_as(desktop: &Machine) -> std::sync::Arc<rustls::ServerConfig> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

    let authority = desktop.config().join("authority");
    let cert = CertificateDer::from_pem_file(authority.join("cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(authority.join("key.pem")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(tls::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    std::sync::Arc::new(config)
}

/// A cloud authority's URL: `desktop`'s `serve` at `url`, reached through a
/// relay that hides that a machine serves it. Its certificate is `serve`'s,
/// which `root` signed.
fn cloud_in_front_of(desktop: &Machine, root: &TestRoot, url: &str) -> String {
    relay_in_front_of(desktop, root, url, None)
}

/// As [`cloud_in_front_of`], the relay going away as `cut` says.
fn relay_in_front_of(
    desktop: &Machine,
    root: &TestRoot,
    url: &str,
    cut: Option<std::sync::Arc<Cut>>,
) -> String {
    use rustls::pki_types::ServerName;
    use rustls::{ClientConnection, ServerConnection};

    let shown = certified_as(desktop);
    let trusting = root.trusting();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cloud = format!("https://{}", listener.local_addr().unwrap());
    let served = listen_address(url).to_string();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if cut.as_ref().is_some_and(|cut| cut.is_away()) {
                continue;
            }
            let Ok(server) = TcpStream::connect(&served) else {
                continue;
            };
            let name = ServerName::try_from("127.0.0.1").unwrap();
            let from_client = ServerConnection::new(shown.clone()).unwrap();
            let to_server = ClientConnection::new(trusting.clone(), name).unwrap();
            let cut = cut.clone();
            std::thread::spawn(move || {
                relay(
                    rustls::StreamOwned::new(from_client, client),
                    rustls::StreamOwned::new(to_server, server),
                    cut.as_deref(),
                )
            });
        }
    });
    cloud
}

/// When a relay goes away: at the first request that holds `at`, once and for a few seconds,
/// or at each.
#[cfg_attr(not(unix), allow(dead_code))] // only Unix tests make one
struct Cut {
    at: &'static str,
    /// Whether `serve` still gets that request, and only its answer is lost.
    lands: bool,
    /// Whether each such request is cut, and no other ever.
    always: bool,
    since: std::sync::Mutex<Option<Instant>>,
}

impl Cut {
    #[cfg_attr(not(unix), allow(dead_code))] // only Unix tests make one
    fn new(at: &'static str, lands: bool) -> std::sync::Arc<Cut> {
        let since = std::sync::Mutex::default();
        let always = false;
        std::sync::Arc::new(Cut {
            at,
            lands,
            always,
            since,
        })
    }

    /// One that lets no request that holds `at` through.
    #[cfg_attr(not(unix), allow(dead_code))] // only Unix tests make one
    fn each(at: &'static str) -> std::sync::Arc<Cut> {
        std::sync::Arc::new(Cut {
            at,
            lands: false,
            always: true,
            since: Default::default(),
        })
    }

    fn was_made(&self) -> bool {
        self.since.lock().unwrap().is_some()
    }

    fn is_away(&self) -> bool {
        let since = self.since.lock().unwrap();
        !self.always && since.is_some_and(|since| since.elapsed() < Duration::from_secs(2))
    }

    /// Whether `asked`, a connection's requests so far, holds the one to go away at.
    fn is_at(&self, asked: &[u8]) -> bool {
        // A client XORs what it sends over a WebSocket with four bytes, over and over.
        let masked = |sent: &[u8]| {
            let mask: Vec<u8> = (sent.iter().zip(self.at.bytes()))
                .map(|(sent, plain)| sent ^ plain)
                .collect();
            mask.windows(5).all(|w| w[0] == w[4])
        };
        (self.always || !self.was_made()) && asked.windows(self.at.len()).any(masked)
    }

    fn make(&self) -> std::io::Result<()> {
        *self.since.lock().unwrap() = Some(Instant::now());
        Err(std::io::ErrorKind::ConnectionAborted.into())
    }
}

/// Passes bytes both ways until either side closes or `cut` says, hiding `serve`'s `self_hosted`.
fn relay(
    mut client: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    mut server: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    cut: Option<&Cut>,
) -> std::io::Result<()> {
    use std::io::{ErrorKind, Read, Write};

    fn waiting(read: std::io::Result<usize>) -> std::io::Result<Option<usize>> {
        match read {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            read => read.map(Some),
        }
    }

    client.conn.complete_io(&mut client.sock)?;
    server.conn.complete_io(&mut server.sock)?;
    let poll = Some(Duration::from_millis(5));
    client.sock.set_read_timeout(poll)?;
    server.sock.set_read_timeout(poll)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut unmarking = Unmarking::default();
    let mut asked = vec![];
    let mut losing = None;
    loop {
        match waiting(client.read(&mut buffer))? {
            Some(0) => return Ok(()),
            Some(read) => {
                if let Some(cut) = cut {
                    asked.extend_from_slice(&buffer[..read]);
                    if losing.is_none() && cut.is_at(&asked) {
                        if !cut.lands {
                            return cut.make();
                        }
                        losing = Some(cut);
                    }
                }
                server.write_all(&buffer[..read])?
            }
            None => {}
        }
        match waiting(server.read(&mut buffer)) {
            // Answered, so the request landed.
            Ok(Some(_)) if let Some(cut) = losing => return cut.make(),
            Ok(Some(read)) if read > 0 => client.write_all(&unmarking.pass(&buffer[..read]))?,
            // An idle server may have ended its reply, so the client gets what is held.
            Ok(None) => client.write_all(&unmarking.rest())?,
            _ => {
                client.write_all(&unmarking.rest())?;
                client.conn.send_close_notify();
                return client.flush();
            }
        }
    }
}

/// Blanks `serve`'s mark to the same length, so `Content-Length` still holds.
#[derive(Default)]
struct Unmarking {
    held: Vec<u8>,
}

impl Unmarking {
    const MARK: &[u8] = br#""self_hosted":true"#;
    const BLANKED: &[u8] = br#""self_hosted":null"#;

    /// `bytes` after any held before, but for an ending that may begin the mark, held for the next call.
    fn pass(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut ready = self.rest();
        ready.extend_from_slice(bytes);
        while let Some(at) = ready
            .windows(Self::MARK.len())
            .position(|w| w == Self::MARK)
        {
            ready[at..at + Self::MARK.len()].copy_from_slice(Self::BLANKED);
        }
        let begun = (1..Self::MARK.len())
            .rev()
            .find(|&len| ready.ends_with(&Self::MARK[..len]))
            .unwrap_or(0);
        self.held = ready.split_off(ready.len() - begun);
        ready
    }

    fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

#[test]
fn the_cloud_relay_hides_the_mark_however_the_reply_is_split() {
    let reply = br#"{"herds":["alpha"],"self_hosted":true,"published_by":{}}"#;
    let hidden = br#"{"herds":["alpha"],"self_hosted":null,"published_by":{}}"#;
    for size in 1..=reply.len() {
        let mut unmarking = Unmarking::default();
        let mut passed = vec![];
        for chunk in reply.chunks(size) {
            passed.extend(unmarking.pass(chunk));
        }
        passed.extend(unmarking.rest());
        assert_eq!(
            String::from_utf8_lossy(&passed),
            String::from_utf8_lossy(hidden),
            "in chunks of {size}"
        );
    }
}

#[test]
fn the_cloud_relay_passes_on_a_reply_that_ends_partway_through_the_mark() {
    let mut unmarking = Unmarking::default();
    let mut passed = unmarking.pass(br#"{"self_hosted":"#);
    passed.extend(unmarking.rest());
    assert_eq!(passed, br#"{"self_hosted":"#);
}

#[test]
fn the_cloud_relay_sends_a_reply_s_held_end_while_the_server_stays_open() {
    use std::io::{Read, Write};

    let reply = br#"{"self_hosted":"#;
    let root = TestRoot::new();
    let desktop = Machine::new();
    root.certify(&desktop);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let config = certified_as(&desktop);
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        stream.write_all(reply).unwrap();
        stream.flush().unwrap();
        // Stays open until the relay hangs up.
        let _ = stream.read(&mut [0]);
    });

    let cloud = cloud_in_front_of(&desktop, &root, &url);
    let tcp = TcpStream::connect(listen_address(&cloud)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let name = "127.0.0.1".try_into().unwrap();
    let conn = rustls::ClientConnection::new(root.trusting(), name).unwrap();
    let mut client = rustls::StreamOwned::new(conn, tcp);
    let mut got = vec![0; reply.len()];
    let read = client.read_exact(&mut got);
    assert!(read.is_ok(), "the reply's end never came: {read:?}");
    assert_eq!(got, reply);
}

#[test]
fn on_a_cloud_authority_a_joined_machine_adds_to_and_feeds_a_herd_a_device_publishes() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    root.certify(&desktop);
    let (_served, url) = serve(&desktop);
    let cloud = cloud_in_front_of(&desktop, &root, &url);
    let laptop = desktop_with_a_herd();
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path().display().to_string().replace('\\', "/");
    std::fs::write(
        laptop.config().join("herds/alpha.toml"),
        format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
             prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\nsource = \"echo 7\"\nmax = 2\n\
             [worker]\nsandbox = \"off\"\n"
        ),
    )
    .unwrap();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    let other = Machine::new();
    root.trusted_by(&other);
    fakes::executable(
        &other.bin().join("herdr"),
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"status server\") echo '{\"status\": \"running\"}' ;;\n  \"agent list\") echo '{\"result\": {\"agents\": []}}' ;;\n  \"workspace list\") echo '{\"result\": {\"workspaces\": [{\"workspace_id\": \"w1\", \"label\": \"ws\"}]}}' ;;\n  *) exit 1 ;;\nesac\n",
    );
    paired_with(&desktop, &other, &cloud, false);
    status_showing(&other, "host", "alices");
    once_connected(&other, &["herd", "get", "alpha", "repo"]);

    for args in [
        &["feed", "alpha", "--dry-run"][..],
        &["add", "alpha", "pr", "7", "--dry-run"],
    ] {
        let (out, err, code) = other.run_loopherd(args, "");
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
        assert!(
            format!("{out}{err}").contains("pr-7"),
            "{args:?}: {out}{err}"
        );
    }
}

#[test]
fn a_shared_herds_feed_goes_on_while_the_authority_is_down_and_is_published_once_it_is_back() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = Machine::new();
    let repo = tempfile::tempdir().unwrap();
    let repo = repo.path().display().to_string().replace('\\', "/");
    let queue = |source: &str| {
        let herd = format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
             prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\nsource = {source:?}\nmax = 9\n\
             [worker]\nsandbox = \"off\"\n"
        );
        std::fs::write(laptop.config().join("herds/alpha.toml"), herd).unwrap();
    };
    std::fs::create_dir_all(laptop.config().join("herds")).unwrap();
    queue("echo 1");
    fakes::executable(&laptop.bin().join("herdr"), fakes::HERDR);
    let _hosting = hosting_on(&laptop, &desktop, &url);
    let other = Machine::new();
    join_from(&other, &desktop, &url);
    once_connected(&other, &["resume", "alpha"]);
    let grants = laptop.state().join("authority/grants.json");
    let feed = |starts: &str| {
        let (out, err, code) = laptop.run_loopherd(&["feed", "alpha"], "");
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(out.contains(&format!("added {starts}\n")), "{out}{err}");
        out
    };

    let with_it = feed("pr-1");
    drop(served);
    queue("echo 2");
    let without = feed("pr-2");
    let kept = read_json(&grants);
    let (_served, _) = serve_on(&desktop, listen_address(&url));

    let warning = "names were checked on this machine";
    assert!(!with_it.contains(warning), "{with_it}");
    assert_eq!(without.matches(warning).count(), 1, "{without}");
    assert_eq!(
        kept["herds"]["alpha"]["pr-2"]["unpublished"], true,
        "{kept}"
    );
    let start = Instant::now();
    loop {
        let log = std::fs::read_to_string(log_of(&desktop, "alpha")).unwrap();
        let published = |line: &str| line.contains("ledger.member_set") && line.contains("pr-2");
        let kept = read_json(&grants);
        if log.lines().any(published) && kept["herds"]["alpha"]["pr-2"].is_null() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(40), "{kept}\n{log}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn listen_address(url: &str) -> &str {
    url.strip_prefix("https://").unwrap()
}

#[test]
fn an_authority_whose_certificate_chains_to_a_trusted_root_is_joined_without_a_pin() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    root.certify(&desktop);
    let (served, url) = serve(&desktop);

    let said = paired_with(&desktop, &laptop, &url, false);
    assert!(
        said.contains("chains to a root this machine trusts"),
        "{said}"
    );
    assert!(!said.contains("sha256"), "{said}");
    let client = read_json(&laptop.config().join("authority/client.json"));
    assert_eq!(client.get("pin"), None, "{client}");

    drop(served);
    root.certify(&desktop);
    let (served, _) = serve_on(&desktop, listen_address(&url));
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!(
        code,
        Some(0),
        "a renewed certificate from the same root: {out}{err}"
    );

    drop(served);
    let authority = desktop.config().join("authority");
    std::fs::remove_file(authority.join("cert.pem")).unwrap();
    std::fs::remove_file(authority.join("key.pem")).unwrap();
    let (_served, _) = serve_on(&desktop, listen_address(&url));
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_ne!(code, Some(0), "a self-signed certificate: {out}{err}");
    assert!(err.contains("invalid peer certificate"), "{err}");
}

#[test]
fn after_a_public_join_a_trusted_roots_certificate_for_another_name_is_refused() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    root.certify(&desktop);
    let (served, url) = serve(&desktop);
    paired_with(&desktop, &laptop, &url, false);

    drop(served);
    root.certify_as(&desktop, &["desk.lan"]);
    let (_served, _) = serve_on(&desktop, listen_address(&url));
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");

    assert_ne!(code, Some(0), "{out}{err}");
    assert!(err.contains("not valid for name"), "{err}");
}

#[test]
fn a_self_signed_authority_is_pinned_and_refused_once_it_shows_another_certificate_even_a_trusted_one()
 {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    let (served, url) = serve(&desktop);

    let said = paired_with(&desktop, &laptop, &url, true);
    assert!(said.contains("matches --pin"), "{said}");
    let client = read_json(&laptop.config().join("authority/client.json"));
    assert_eq!(client["pin"].as_str().map(str::len), Some(64), "{client}");

    drop(served);
    root.certify(&desktop);
    let (_served, _) = serve_on(&desktop, listen_address(&url));
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_ne!(code, Some(0), "{out}{err}");
    assert!(err.contains("isn't the paired one"), "{err}");
}

#[test]
fn pair_prints_the_laptops_join_command_with_the_pin_and_no_bare_fingerprint() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);

    let (said, err, code) = desktop.run(&["pair", "--url", "https://desk.lan:7443"], "");
    assert_eq!(code, Some(0), "{err}");
    let pin = pin_in(&said);
    assert_eq!(pin.len(), 64, "{said}");
    assert!(pin.bytes().all(|b| b.is_ascii_hexdigit()), "{said}");
    assert!(
        said.contains(&format!(
            "on a laptop, run: loopherd authority join https://desk.lan:7443 --pin {pin}\n"
        )),
        "{said}"
    );
    assert!(!said.contains("certificate sha256"), "{said}");

    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(
        said.contains(&format!(
            "on a laptop, run: loopherd authority join https://<host>:<port> --pin {pin}\n"
        )),
        "{said}"
    );
    assert!(
        said.contains("no phone link: set [authority] listen"),
        "{said}"
    );
    assert!(!said.contains("certificate sha256"), "{said}");

    let laptop = Machine::new();
    paired_with(&desktop, &laptop, &url, true);
    let client = read_json(&laptop.config().join("authority/client.json"));
    assert_eq!(client["pin"], pin, "{client}");
}

#[test]
fn pair_with_a_url_naming_no_port_prints_it_in_the_join_command_and_the_phone_link() {
    let desktop = Machine::new();
    let (_served, _) = serve(&desktop);
    for given in ["https://desk.lan", "https://desk.lan/"] {
        let (said, err, code) = desktop.run(&["pair", "--url", given], "");
        assert_eq!(code, Some(0), "{err}");
        assert!(
            said.contains("run: loopherd authority join https://desk.lan --pin "),
            "{given}: {said}"
        );
        assert!(
            said.contains("on a phone, open https://desk.lan/phone#code="),
            "{given}: {said}"
        );
    }
}

#[test]
fn devices_marks_the_ones_paired_from_the_phone_page() {
    let desktop = Machine::new();
    let authority = desktop.config().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let devices = r#"{"devices": [
        {"name": "laptop", "token_sha256": "00", "paired_at": "2026-12-01T00:00:00Z"},
        {"name": "pocket", "token_sha256": "01", "paired_at": "2026-12-01T00:00:00Z", "phone": true}
    ]}"#;
    std::fs::write(authority.join("devices.json"), devices).unwrap();
    let (said, err, code) = desktop.run(&["devices"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        said,
        "laptop  dana  paired 2026-12-01T00:00:00Z\npocket  dana  paired 2026-12-01T00:00:00Z  phone\n"
    );
}

#[test]
fn pair_with_only_loopback_listen_addresses_prints_no_phone_link() {
    let desktop = Machine::new();
    let listen = "[authority]\nlisten = [\"127.0.0.1:7443\", \"[::1]:7443\"]\n";
    std::fs::create_dir_all(desktop.config()).unwrap();
    std::fs::write(desktop.config().join("config.toml"), listen).unwrap();

    let (said, err, code) = desktop.run(&["pair"], "");

    assert_eq!(code, Some(0), "{err}");
    assert!(said.contains("no phone link: "), "{said}");
    assert!(said.contains("or pass --url"), "{said}");
    assert!(!said.contains("/phone#code="), "{said}");
    assert!(said.contains("join https://<host>:<port> --pin"), "{said}");
}

#[test]
fn a_join_without_a_pin_refuses_a_self_signed_authority_pointing_at_pair() {
    let desktop = Machine::new();
    let laptop = Machine::new();
    let (_served, url) = serve(&desktop);
    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    let pin = pin_in(&said);

    let (out, err, code) = laptop.run(
        &["join", &url, "--device", "laptop"],
        &format!("{}\n", code_in(&said)),
    );
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("doesn't chain to a root this machine trusts"),
        "{err}"
    );
    assert!(err.contains("loopherd authority pair"), "{err}");
    assert!(!out.contains(&pin) && !err.contains(&pin), "{out}{err}");
    assert!(!out.contains("pairing code"), "{out}");
    assert!(!laptop.config().join("authority/client.json").exists());
}

#[test]
fn a_trusted_roots_certificate_for_another_name_is_refused_saying_why_and_joined_only_by_its_pin() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    root.certify_as(&desktop, &["desk.lan"]);
    let (_served, url) = serve(&desktop);

    let (out, err, code) = laptop.run(&["join", &url, "--device", "laptop"], "");

    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("doesn't chain to a root this machine trusts (invalid peer certificate"),
        "{err}"
    );
    assert!(err.contains("not valid for name"), "{err}");
    assert!(!out.contains("pairing code"), "{out}");
    let client_json = laptop.config().join("authority/client.json");
    assert!(!client_json.exists());

    let said = paired_with(&desktop, &laptop, &url, true);
    assert!(said.contains("matches --pin"), "{said}");
    let client = read_json(&client_json);
    assert_eq!(client["pin"].as_str().map(str::len), Some(64), "{client}");
}

#[test]
fn doctor_on_a_joined_machine_without_its_pairing_points_at_the_join_command_pair_prints() {
    let laptop = Machine::new();
    std::fs::create_dir_all(laptop.config()).unwrap();
    std::fs::write(
        laptop.config().join("config.toml"),
        "authority = \"https://desk.lan:7443\"\n",
    )
    .unwrap();

    let (out, err, _) = laptop.run_loopherd(&["doctor", "--json"], "");

    let checks: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
    let account = checks["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "gh account")
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(
        account["fix"],
        "pair again with the `loopherd authority join` command \
         the host's `loopherd authority pair` prints",
        "{account}"
    );
}

#[test]
fn a_pin_pins_even_a_trusted_certificate_and_a_rejoin_that_switches_mode_says_so() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    root.certify(&desktop);
    let (_served, url) = serve(&desktop);
    let client_json = laptop.config().join("authority/client.json");

    let said = paired_with(&desktop, &laptop, &url, false);
    assert!(!said.contains("was pinned"), "{said}");
    assert_eq!(read_json(&client_json).get("pin"), None);

    desktop.run(&["revoke", "laptop"], "");
    let said = paired_with(&desktop, &laptop, &url, true);
    let pin = read_json(&client_json)["pin"].as_str().unwrap().to_string();
    assert_eq!(pin.len(), 64);
    assert!(
        said.contains(&format!(
            "{url} was trusted through the roots; now pinned to {pin}\n"
        )),
        "{said}"
    );

    desktop.run(&["revoke", "laptop"], "");
    let said = paired_with(&desktop, &laptop, &url, false);
    assert!(
        said.contains(&format!(
            "{url} was pinned to {pin}; now trusted through this machine's roots\n"
        )),
        "{said}"
    );
    assert_eq!(read_json(&client_json).get("pin"), None);
}

#[test]
fn a_machine_joined_in_another_spelling_of_the_host_keeps_its_place_and_its_shares() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    root.certify_as(&desktop, &["localhost"]);
    let (_served, url) = serve(&desktop);
    let port = url.rsplit_once(':').unwrap().1;
    let now = format!("https://localhost:{port}");
    let before = format!("https://LocalHost:{port}");
    let config = laptop.config().join("config.toml");
    let client_json = laptop.config().join("authority/client.json");

    let said = paired_with(&desktop, &laptop, &before, false);
    assert!(said.contains(&format!("joined {now} as laptop")), "{said}");
    assert_eq!(read_json(&client_json)["url"], *now);
    assert_eq!(read_json(&client_json).get("key"), None);

    // As a loopherd that kept the host as typed left it.
    for file in ["authority/client.json", "authority/private/token.json"] {
        let file = laptop.config().join(file);
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace(&now, &before)).unwrap();
    }
    let joined = format!("authority = \"{before}\"\nhost = \"laptop\"\n");
    let shared = format!("{joined}\n[shared]\nalpha = true\n");
    std::fs::write(&config, shared).unwrap();
    let key = {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(&before);
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!(code, Some(0), "{out}{err}");

    for again in [format!("https://localhost.:{port}"), now.clone(), before] {
        desktop.run(&["revoke", "laptop"], "");
        let said = paired_with(&desktop, &laptop, &again, false);

        assert!(!said.contains("replaces"), "{again}: {said}");
        assert!(!said.contains("emptied"), "{again}: {said}");
        let client = read_json(&client_json);
        assert_eq!(client["url"], *now, "{again}");
        // What this machine keeps of the authority is filed under it.
        assert_eq!(client["key"], *key, "{again}");
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains(&format!("authority = \"{now}\"")), "{text}");
        assert!(text.contains("alpha = true"), "{text}");
        let (out, err, code) = laptop.run_loopherd(&["herds"], "");
        assert_eq!(code, Some(0), "{again}: {out}{err}");
    }

    // A pin has a key of its own, and the one without it is found again after.
    for (pinned, lost) in [(true, false), (false, false), (true, true), (false, true)] {
        if lost {
            std::fs::remove_file(&client_json).unwrap();
        }
        desktop.run(&["revoke", "laptop"], "");
        paired_with(&desktop, &laptop, &now, pinned);
        let client = read_json(&client_json);
        assert_eq!(client.get("pin").is_some(), pinned, "{client}");
        assert_eq!(client["key"], *key, "pinned {pinned}, lost {lost}");
    }

    let text = std::fs::read_to_string(&client_json).unwrap();
    std::fs::write(&config, "authority = [\n").unwrap();
    let (_, err, code) = laptop.run(&["join", &now, "--device", "laptop"], "");
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(std::fs::read_to_string(&client_json).unwrap(), text);
}

#[test]
fn a_rejoin_after_client_json_was_lost_goes_on_in_the_folder_of_the_old_spelling() {
    let root = TestRoot::new();
    let desktop = Machine::new();
    let laptop = Machine::new();
    root.trusted_by(&laptop);
    root.certify_as(&desktop, &["localhost"]);
    let (_served, url) = serve(&desktop);
    let port = url.rsplit_once(':').unwrap().1;
    let now = format!("https://localhost:{port}");
    let before = format!("https://LocalHost:{port}");
    paired_with(&desktop, &laptop, &before, false);
    // As a loopherd that kept the host as typed left it, once its pairing was removed.
    let config = laptop.config().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace(&now, &before)).unwrap();
    std::fs::remove_dir_all(laptop.config().join("authority")).unwrap();
    use sha2::Digest;
    let digest = sha2::Sha256::digest(&before);
    let key: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let cursors = laptop.state().join("authority/cursors").join(&key[..16]);
    std::fs::create_dir_all(cursors).unwrap();

    desktop.run(&["revoke", "laptop"], "");
    paired_with(&desktop, &laptop, &before, false);

    for file in ["authority/client.json", "authority/private/token.json"] {
        let kept = read_json(&laptop.config().join(file));
        assert_eq!(kept["url"], *now, "{file}");
        assert_eq!(kept["key"], *key, "{file}");
    }
}

#[test]
fn serve_with_no_listen_flag_and_no_listen_in_config_refuses_to_start() {
    let desktop = Machine::new();
    let (_, said, code) = desktop.run(&["serve"], "");
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("no address to listen on"), "{said}");
    assert!(!desktop.state().join("authority").exists());
}

#[test]
fn serve_refuses_on_a_machine_paired_with_another_authority_and_writes_no_owner_token() {
    for config in [
        "authority = \"https://desk:7443\"\n",
        "[authority]\nurl = \"https://desk:7443\"\n",
    ] {
        let laptop = Machine::new();
        std::fs::create_dir_all(laptop.config()).unwrap();
        std::fs::write(laptop.config().join("config.toml"), config).unwrap();

        let (_, said, code) = laptop.run(&["serve", "--listen", "127.0.0.1:0"], "");

        assert_eq!(code, Some(1), "{said}");
        assert!(
            said.contains("this machine is paired with another authority"),
            "{said}"
        );
        assert!(!laptop.config().join("authority/local.json").exists());
    }
}

/// Leaves `machine` holding a pairing with another authority and a `config.toml` that doesn't parse.
fn paired_with_a_broken_config(machine: &Machine) {
    let authority = machine.config().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let client = r#"{"url": "https://desk:7443", "device": "laptop", "token": "t", "pin": "00"}"#;
    std::fs::write(authority.join("client.json"), client).unwrap();
    std::fs::write(machine.config().join("config.toml"), "host = \n").unwrap();
}

#[test]
fn serve_with_an_unreadable_config_refuses_on_a_paired_machine_and_writes_no_owner_token() {
    let laptop = Machine::new();
    paired_with_a_broken_config(&laptop);

    // Only the first line is read before asserting, so a `serve` that wrongly starts can't hang the test.
    let mut child = laptop
        .command(&["serve", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut served = Served(child);
    let mut said = String::new();
    stderr.read_line(&mut said).unwrap();

    assert!(
        said.contains("this machine is paired with another authority"),
        "{said}"
    );
    assert_eq!(served.0.wait().unwrap().code(), Some(1));
    assert!(!laptop.config().join("authority/local.json").exists());
}

#[test]
fn serve_with_an_unreadable_config_proceeds_on_a_machine_that_has_served() {
    let desktop = Machine::new();
    drop(serve(&desktop));
    let local = desktop.config().join("authority/local.json");
    assert!(local.exists());
    paired_with_a_broken_config(&desktop);

    let (_served, url) = serve(&desktop);

    assert_eq!(read_json(&local)["url"], url);
}

/// What `desktop`'s latest `serve` printed on stdout, once that holds `line`.
fn serve_said(desktop: &Machine, line: &str) -> String {
    let start = Instant::now();
    loop {
        let said = std::fs::read_to_string(desktop.0.path().join("serve.out")).unwrap();
        if said.contains(line) {
            return said;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{said}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_first_serve_shares_the_herds_its_log_holds_and_names_how_to_share_the_rest() {
    let desktop = desktop_with_a_herd();
    drop(serve_until_logged(&desktop, "alpha"));
    unlisted(&desktop);
    define(&desktop, "beta");
    // What it wrote is said even if it then can't listen, as no later start says it.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let (out, err, code) = desktop.run_loopherd(&["authority", "serve", "--listen", &addr], "");
    assert_ne!(code, Some(0), "{out}{err}");
    for line in ["wrote [shared] alpha = true\n", "herd share beta"] {
        assert!(out.contains(line), "{out}{err}");
    }
    unlisted(&desktop);

    let (_served, url) = serve_as_is(&desktop, "127.0.0.1:0");

    let said = serve_said(&desktop, "herd share beta");
    assert!(said.contains("wrote [shared] alpha = true\n"), "{said}");
    let config = config_of(&desktop);
    assert!(config.ends_with("[shared]\nalpha = true\n"), "{config:?}");
    assert!(config.contains("shared_on = \"serve\"\n"), "{config:?}");
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    let status = status_once(&laptop, "working");
    assert_eq!(status["herds"].as_array().unwrap().len(), 1, "{status}");
    assert!(!log_of(&desktop, "beta").exists());
}

/// Takes what a `serve` of this version wrote out of `desktop`'s config.toml.
fn unlisted(desktop: &Machine) {
    let config = config_of(desktop).replace("shared_on = \"serve\"\n", "");
    let config = config.split("\n[shared]").next().unwrap();
    std::fs::write(desktop.config().join("config.toml"), config).unwrap();
}

#[test]
fn a_herd_taken_off_the_list_is_gone_from_every_answer_while_serve_still_holds_its_log() {
    let desktop = desktop_with_a_herd();
    define(&desktop, "beta");
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    once_published(&laptop, &["alpha", "beta"]);

    let config = config_of(&desktop).replace("alpha = true\n", "");
    std::fs::write(desktop.config().join("config.toml"), config).unwrap();

    once_gone(&laptop, "alpha");
    assert!(log_of(&desktop, "alpha").exists());
    once_published(&laptop, &["beta"]);
}

#[test]
fn a_machine_that_no_longer_serves_still_renames_and_removes_a_herd_it_served() {
    let desktop = desktop_with_a_herd();
    std::fs::remove_file(desktop.state().join("ledger.json")).unwrap();
    drop(serve_until_logged(&desktop, "alpha"));
    unlisted(&desktop);

    for args in [&["rename", "alpha", "gamma"][..], &["remove", "gamma"]] {
        let args = [&["herd"], args].concat();
        let (out, err, code) = desktop.run_loopherd(&args, "");
        assert_eq!(code, Some(0), "{out}{err}");
    }
    assert!(!config_of(&desktop).contains("gamma"));
}

#[test]
fn a_list_for_an_authority_joined_before_shares_nothing_on_serve_nor_there_again() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    drop(hosting_on(&laptop, &desktop, &url));
    let joined = config_of(&laptop);
    let line = joined
        .lines()
        .find(|l| l.starts_with("authority = "))
        .unwrap();
    let config = laptop.config().join("config.toml");
    std::fs::write(&config, joined.replace(line, "")).unwrap();

    let (serving, own) = serve_as_is(&laptop, "127.0.0.1:0");
    let said = serve_said(&laptop, "herd share alpha");
    for what in [
        "took alpha off [shared]",
        "written for another authority",
        "joins that authority again, it shares none of its herds there until",
        "shares no herd of this machine's",
    ] {
        assert!(said.contains(what), "{said}");
    }
    let guest = Machine::new();
    join_from(&guest, &laptop, &own);
    once_gone(&guest, "alpha");
    assert!(!log_of(&laptop, "alpha").exists());

    drop(serving);
    std::fs::write(&config, format!("{line}\n{}", config_of(&laptop))).unwrap();
    let (out, err, _) = laptop.run_loopherd(&["herds"], "");
    assert!(out.contains("alpha  private"), "{out}{err}");
    let _hosting = start_hosting(&laptop);
    share(&laptop, "alpha");
    assert!(config_of(&laptop).contains("[shared]\nalpha = \"20"));
}

/// A `serve` of `desktop`'s, once its log holds `herd`.
fn serve_until_logged(desktop: &Machine, herd: &str) -> Served {
    let (served, _) = serve(desktop);
    once_written(&log_of(desktop, herd), 1);
    served
}

#[test]
fn a_serving_machine_shares_a_private_herd_without_a_pairing_and_keeps_it_by_its_new_name() {
    let desktop = desktop_with_a_herd();
    std::fs::remove_file(desktop.state().join("ledger.json")).unwrap();
    let share = ["herd", "share", "alpha", "--yes"];
    std::fs::create_dir_all(desktop.config()).unwrap();
    let listen = "host = \"desktop\"\n[authority]\nlisten = [\"127.0.0.1:0\"]\n";
    std::fs::write(desktop.config().join("config.toml"), listen).unwrap();
    let (_, err, code) = desktop.run_loopherd(&share, "");
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("no `loopherd authority serve` runs here"),
        "{err}"
    );
    let (_served, url) = serve_as_is(&desktop, "127.0.0.1:0");
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    assert!(!log_of(&desktop, "alpha").exists());

    let (out, err, code) = desktop.run_loopherd(&["herd", "share", "alpha"], "");
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("No command undoes this yet"), "{out}");
    assert!(!config_of(&desktop).contains("[shared]"));
    let (out, err, code) = desktop.run_loopherd(&share, "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("shared alpha on this machine's"), "{out}");
    assert!(config_of(&desktop).contains("[shared]\nalpha = \"20"));
    once_published(&laptop, &["alpha"]);

    let (out, err, code) = desktop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    once_published(&laptop, &["gamma"]);
    let config = config_of(&desktop);
    assert!(config.contains("[shared]\ngamma = \"20") && !config.contains("alpha"));

    let (out, err, code) = desktop.run_loopherd(&["herd", "remove", "gamma"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!config_of(&desktop).contains("[shared]"));
    once_gone(&laptop, "gamma");
    define(&desktop, "gamma");
    let (out, err, code) = desktop.run_loopherd(&["herd", "share", "gamma", "--dry-run"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("herd.defined"), "a new herd is private: {out}");
}

#[test]
fn init_on_a_serving_machine_makes_a_private_herd_and_refuses_a_name_a_device_publishes() {
    let desktop = Machine::new();
    let (_served, url) = serve_as_is(&desktop, "127.0.0.1:0");
    let laptop = desktop_with_a_herd();
    let _hosting = hosting_on(&laptop, &desktop, &url);
    let repo = desktop.0.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let commit = "-c user.name=t -c user.email=t@example.com commit -q --allow-empty -m made";
    let commit: Vec<_> = commit.split(' ').collect();
    // Its own origin, so that nothing leaves this machine.
    let origin = ["remote", "add", "origin", "."];
    for args in [
        &["init", "-q"][..],
        &commit,
        &origin,
        &["fetch", "-q", "origin"],
    ] {
        let made = Command::new("git").args(args).current_dir(&repo).status();
        assert!(made.unwrap().success());
    }
    let init = |herd: &str| {
        let args = [
            "init",
            "--herd",
            herd,
            "--no-github",
            "--tracker",
            "local",
            "--check",
            "true",
        ];
        let out = desktop.loopherd(&args).current_dir(&repo).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
        (text(&out.stdout), text(&out.stderr), out.status.code())
    };

    let (_, err, code) = init("alpha");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("alices publishes a herd alpha"), "{err}");

    let (out, err, code) = init("beta");
    assert_eq!(code, Some(0), "{out}{err}");
    let how = "beta is private to this machine; `loopherd herd share beta` publishes it on";
    assert!(out.contains(how), "{out}");
}

/// Adds `body` to `desktop`'s log of herd `alpha` as its host does, while nothing serves it.
fn logged_unserved(desktop: &Machine, write_id: &str, body: Value) -> usize {
    logged_unserved_in("alpha", desktop, write_id, body)
}

/// [`logged_unserved`] in `herd`'s log.
fn logged_unserved_in(herd: &str, desktop: &Machine, write_id: &str, body: Value) -> usize {
    use std::io::Write;
    let journal = desktop
        .state()
        .join(format!("authority/log/{herd}.journal"));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap();
    let line = serde_json::json!({"write_id": write_id, "body": body});
    writeln!(file, "{line}").unwrap();
    std::fs::read_to_string(journal).unwrap().lines().count()
}

/// `path`'s text once it holds `lines` lines, within ten seconds.
fn once_written(path: &Path, lines: usize) -> String {
    let start = Instant::now();
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.lines().count() >= lines {
            return text;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{text:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn a_shepherd_replies_to_a_claimed_phone_message_from_the_host_and_a_joined_machine() {
    let desktop = desktop_with_a_herd();
    let told = desktop.0.path().join("told");
    let command = desktop.bin().join("tell-human");
    fakes::executable(
        &command,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", told.display()),
    );
    std::fs::write(
        desktop.config().join("config.toml"),
        format!(
            "host = \"desktop\"\n[notify]\nenabled = true\nherdr = false\n\
             kinds = [\"shepherd_reply\"]\ncommand = \"{} {{kind}} {{member}} {{herd}} {{text}}\"\n",
            command.display()
        ),
    )
    .unwrap();
    let (served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    drop(served);
    let message = serde_json::json!({
        "kind": "shepherd.message", "from": "dana", "at": "2026-12-21T10:00:00Z",
        "about": "alpha", "text": "what needs me?",
    });
    let seq = logged_unserved(&desktop, "authority:shepherd-message-1", message);
    let address = url.strip_prefix("https://").unwrap();
    let (_served, _) = serve_on(&desktop, address);
    let id = format!("alpha/{seq}");
    let reply = |machine: &Machine, id: &str, text: &str| {
        machine.run_loopherd(&["shepherd", "reply", id, text], "")
    };

    let (out, err, code) = reply(&desktop, &id, "too soon");
    assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");
    assert!(err.contains(&format!("{id} isn't claimed yet")), "{err}");

    let settings = desktop.claude().join("settings.json");
    let settings = settings.to_str().unwrap();
    let (out, err, code) = desktop.run_loopherd(&["install-hook", "--settings", settings], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let wakes = || desktop.run_loopherd(&["watch", "--timeout", "20"], "");
    // The first wake may hold only lh-1's report, if it comes before the claim is answered.
    let (out, err, _) = std::iter::repeat_with(wakes)
        .take(3)
        .find(|(out, ..)| out.contains("phone message"))
        .expect("a watch prints the message");
    let ends = format!("reply with: loopherd shepherd reply {id} \"<text>\"\n");
    assert!(out.ends_with(&ends), "{out}{err}");

    let said = format!("replied to {id}\n");
    let from_host = reply(&desktop, &id, "looking");
    assert_eq!(from_host, (said.clone(), String::new(), Some(0)));
    let file = laptop.0.path().join("reply.md");
    std::fs::write(&file, "nothing: `lh-1` is \"done\"").unwrap();
    let file = file.to_str().unwrap();
    let from_laptop = laptop.run_loopherd(&["shepherd", "reply", &id, "--text-file", file], "");
    assert_eq!(from_laptop, (said, String::new(), Some(0)));

    let sent = once_written(&told, 2);
    let line = "shepherd_reply shepherd alpha replied on the phone page\n";
    assert_eq!(sent, line.repeat(2));

    let (_, err, code) = reply(&laptop, "beta/1", "hi");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains(&format!("{url} has no herd beta")), "{err}");
    let in_a_workers_pane = desktop
        .loopherd(&["shepherd", "reply", &id, "forged"])
        .env("HERDR_PANE_ID", "w1:p1")
        .env_remove("HERDR_SOCKET_PATH")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&in_a_workers_pane.stderr);
    assert_eq!(in_a_workers_pane.status.code(), Some(1), "{err}");
    assert!(
        err.contains("replying to a phone message is the shepherd's"),
        "{err}"
    );
}

/// A machine of `person`'s that follows `desktop` at `url` as `device` and has watched it
/// once, with the file its notify command writes to before it exits with `code`.
#[cfg(unix)]
fn notified_machine(
    desktop: &Machine,
    url: &str,
    person: &str,
    device: &str,
    code: i32,
) -> (Machine, PathBuf) {
    let laptop = Machine::new();
    let told = laptop.0.path().join("told");
    let command = laptop.bin().join("tell-human");
    fakes::executable(
        &command,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexit {code}\n",
            told.display()
        ),
    );
    let pair = ["pair", "--person", person];
    joined_as(device, desktop, &laptop, url, true, &pair);
    let config = laptop.config().join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap_or_default();
    text.push_str(&format!(
        "\n[notify]\nenabled = true\nherdr = false\n\
         command = \"{} {{kind}} {{herd}} {{member}} {{text}}\"\n",
        command.display()
    ));
    std::fs::write(&config, text).unwrap();
    status_once(&laptop, "working");
    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!(code, Some(2), "{out}{err}");
    (laptop, told)
}

#[cfg(unix)]
#[test]
fn a_keepers_joined_machine_prints_a_merge_untagged_and_notifies_of_a_question_from_there() {
    let desktop = desktop_with_a_herd();
    let prs = desktop.0.path().join("prs");
    std::fs::write(&prs, "").unwrap();
    let definition = format!(
        "repo = {:?}\nworkspace = \"w\"\nkeeper = \"alice\"\n[template.card]\nparams = [\"n\"]\n\
         name = \"lh-{{n}}\"\nprompt = \"work\"\nmerged = \"grep . '{}'\"\n",
        desktop.0.path(),
        prs.display()
    );
    std::fs::write(desktop.config().join("herds/alpha.toml"), definition).unwrap();
    let ledger = desktop.state().join("ledger.json");
    let mut members: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    members["lh-1"]["template"] = "card".into();
    members["lh-1"]["params"] = serde_json::json!({"n": "1"});
    std::fs::write(&ledger, members.to_string()).unwrap();
    let (served, url) = serve(&desktop);
    let (alices, alice_told) = notified_machine(&desktop, &url, "alice", "alices", 3);
    let (bobs, bob_told) = notified_machine(&desktop, &url, "bob", "bobs", 3);
    drop(served);

    std::fs::write(&prs, "7\n").unwrap();
    report(&desktop, "question", "which base?");
    let (_served, _) = serve_on(&desktop, url.strip_prefix("https://").unwrap());
    // One wake may hold the question alone.
    let seen = |laptop: &Machine| {
        let mut seen = String::new();
        for _ in 0..3 {
            seen += &laptop.run_loopherd(&["watch", "--timeout", "20"], "").0;
            if seen.contains("lh-1 merged") && seen.contains("which base?") {
                break;
            }
        }
        seen
    };

    let lines = seen(&alices);
    assert!(lines.contains("lh-1 merged\n"), "{lines}");
    assert_eq!(
        once_written(&alice_told, 1),
        "question alpha lh-1 which base?\n"
    );
    let bobs_lines = seen(&bobs);
    assert!(
        bobs_lines.contains("lh-1 merged (keeper: alice)\n"),
        "{bobs_lines}"
    );
    assert!(bobs_lines.contains("which base?"), "{bobs_lines}");
    assert!(!bob_told.exists(), "only the keeper is notified");

    // The wake after the question's says that its notification failed.
    let mut said = lines;
    if !said.contains("notify command failed") {
        said = alices.run_loopherd(&["watch", "--timeout", "20"], "").0;
    }
    assert!(said.contains("notify command failed (exit 3)"), "{said}");
    let (said, _, code) = alices.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!((said.as_str(), code), ("", Some(2)), "it is said once");

    let late = Machine::new();
    let pair = ["pair", "--person", "alice"];
    joined_as("alices-2", &desktop, &late, &url, true, &pair);
    let (said, err, code) = late.run_loopherd(&["watch", "--timeout", "20"], "");
    assert_eq!((said.as_str(), code), ("lh-1 merged\n", Some(0)), "{err}");
    let (said, _, code) = late.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!((said.as_str(), code), ("", Some(2)), "it is said once");
}

#[cfg(unix)]
#[test]
fn a_led_herds_worker_notifies_its_keeper_on_another_machine_once_and_wakes_no_shepherd() {
    let desktop = desktop_with_a_herd();
    let definition = "repo = \"/r\"\nkeeper = \"alice\"\n";
    std::fs::write(desktop.config().join("herds/alpha.toml"), definition).unwrap();
    let (_served, url) = serve(&desktop);
    let (alices, alice_told) = notified_machine(&desktop, &url, "alice", "alices", 0);
    let (failing, _) = notified_machine(&desktop, &url, "alice", "alices-2", 3);
    let (bobs, bob_told) = notified_machine(&desktop, &url, "bob", "bobs", 0);
    let ledger = desktop.state().join("ledger.json");
    let mut members = read_json(&ledger);
    members["lead-alpha"] = serde_json::json!({
        "name": "lead-alpha", "pane_id": "w1:p-lead", "session_id": null, "repo": "/",
        "worktree": null, "workspace": "w1", "prompt": "lead", "prompt_sent": true,
        "created": "2026-12-19T09:00:00Z", "role": "lead", "herd": "alpha",
    });
    std::fs::write(&ledger, members.to_string()).unwrap();
    once_logged(&desktop, "alpha", "lead-alpha");

    let printed = alices.0.path().join("printed");
    let watch = alices
        .loopherd(&["watch"])
        .stdout(std::fs::File::create(&printed).unwrap())
        .stderr(Stdio::null())
        .spawn();
    let mut watch = Served(watch.unwrap());
    report(&desktop, "question", "which base?");
    let blocked =
        serde_json::json!({"at": "2026-12-17T10:01:00Z", "kind": "blocked", "reason": "Bash"});
    mailed(&desktop, "lh-1", blocked);

    let told = || {
        let text = once_written(&alice_told, 2);
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        lines.sort();
        lines
    };
    let once = [
        "blocked alpha lh-1 blocked: Bash",
        "question alpha lh-1 which base?",
    ];
    assert_eq!(told(), once);
    assert!(watch.0.try_wait().unwrap().is_none(), "the watch ended");
    drop(watch);
    assert_eq!(std::fs::read_to_string(&printed).unwrap(), "");
    for laptop in [&alices, &bobs] {
        let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "1"], "");
        assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");
    }
    assert_eq!(told(), once, "the next watch sends neither again");
    assert!(!bob_told.exists(), "only the keeper is notified");

    let (said, err, code) = failing.run_loopherd(&["watch", "--timeout", "30"], "");
    assert_eq!(code, Some(0), "{said}{err}");
    assert!(said.starts_with("shepherd note"), "{said}");
    assert!(said.contains("notify command failed (exit 3)"), "{said}");
    assert!(!said.contains("lh-1"), "{said}");
    let (said, err, code) = failing.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!((said.as_str(), code), ("", Some(2)), "said once: {err}");
}

#[cfg(unix)]
#[test]
fn a_serve_told_to_stop_kills_the_check_command_it_was_running() {
    let desktop = desktop_with_a_herd();
    let pid = desktop.0.path().join("pid");
    let definition = format!(
        "repo = {:?}\nworkspace = \"w\"\n[template.card]\nparams = [\"n\"]\n\
         name = \"lh-{{n}}\"\nprompt = \"work\"\n\
         merged = \"echo $$ > pid.new; mv pid.new pid; sleep 50; true\"\n",
        desktop.0.path(),
    );
    std::fs::write(desktop.config().join("herds/alpha.toml"), definition).unwrap();
    let ledger = desktop.state().join("ledger.json");
    let mut members: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
    members["lh-1"]["template"] = "card".into();
    members["lh-1"]["params"] = serde_json::json!({"n": "1"});
    std::fs::write(&ledger, members.to_string()).unwrap();
    let (mut served, _) = serve(&desktop);
    let within = |what: &str, done: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    within("no check ran", &mut || pid.exists());
    let check: i32 = std::fs::read_to_string(&pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // SAFETY: only sends a signal, to the child started above.
    assert_eq!(
        unsafe { libc::kill(served.0.id() as i32, libc::SIGTERM) },
        0
    );

    let mut code = None;
    within("serve still runs", &mut || {
        code = served.0.try_wait().unwrap();
        code.is_some()
    });
    // SAFETY: signal 0 only asks whether the process is there.
    let runs = unsafe { libc::kill(check, 0) } == 0;
    if runs {
        // SAFETY: only sends a signal, to the check's own group.
        unsafe { libc::killpg(check, libc::SIGKILL) };
    }
    assert!(!runs, "the check outlived serve, which ended with {code:?}");
    assert_eq!(code.unwrap().code(), Some(0));
}

/// `serve` takes a claim from no device, so this shows only that the hosting
/// machine's watch and reply reach its own runner through the authority; a
/// claim that a cloud authority takes is tested in `src/shepherd_inbox.rs`.
#[cfg(unix)]
#[test]
fn a_host_on_a_remote_authority_claims_and_replies_to_its_herds_messages_through_it() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    let hosting = hosting_on(&laptop, &desktop, &url);
    let journal = desktop.state().join("authority/log/alpha.journal");
    once_written(&journal, 1);
    drop((hosting, served));
    let message = serde_json::json!({
        "kind": "shepherd.message", "from": "dana", "at": "2026-12-21T10:00:00Z",
        "about": null, "text": "what needs me?",
    });
    let seq = logged_unserved(&desktop, "authority:shepherd-message-1", message);
    let (_served, _) = serve_on(&desktop, url.strip_prefix("https://").unwrap());
    let _hosting = start_hosting(&laptop);
    let id = format!("alpha/{seq}");

    let reply = || {
        std::thread::sleep(Duration::from_millis(100));
        laptop.run_loopherd(&["shepherd", "reply", &id, "too soon"], "")
    };
    let (out, err, code) = std::iter::repeat_with(reply)
        .take(100)
        .find(|(_, err, _)| !err.contains("is not connected"))
        .expect("the laptop's host connects");
    assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");
    assert!(err.contains(&format!("{id} isn't claimed yet")), "{err}");

    let settings = laptop.claude().join("settings.json");
    let settings = settings.to_str().unwrap();
    let (out, err, code) = laptop.run_loopherd(&["install-hook", "--settings", settings], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let answered = || {
        let (out, _, _) = laptop.run_loopherd(&["watch", "--timeout", "5"], "");
        assert!(!out.contains("phone message"), "{out}");
        let logged = std::fs::read_to_string(&journal).unwrap();
        logged.contains("append alices-shepherd-claimed-")
    };
    assert!(
        std::iter::repeat_with(answered).take(4).any(|done| done),
        "{}",
        std::fs::read_to_string(&journal).unwrap()
    );
}

#[test]
fn a_joined_machines_lead_out_of_its_pane_is_refused_a_reply_and_sends_nothing() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    let start: u64 = fakes::own_start().parse().unwrap();
    let lead = serde_json::json!({"lead-alpha-laptop": {
        "name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "session_id": null, "repo": "/",
        "worktree": null, "workspace": "w1", "prompt": "lead", "prompt_sent": true,
        "created": "2026-12-19T09:00:00Z", "role": "lead", "herd": "alpha",
        "process": {"pid": std::process::id(), "start": start},
    }});
    std::fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let sandbox = laptop.config().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::fs::write(sandbox.join("lead-alpha-laptop.lead.json"), "{}").unwrap();

    let (out, err, code) = laptop.run_loopherd(&["shepherd", "reply", "alpha/1", "forged"], "");

    assert_eq!((out.as_str(), code), ("", Some(1)), "{err}");
    assert!(
        err.contains("refused: replying to a phone message is the shepherd's"),
        "{err}"
    );
    let journal = desktop.state().join("authority/log/alpha.journal");
    let logged = std::fs::read_to_string(journal).unwrap();
    assert!(!logged.contains("shepherd_reply"), "{logged}");
}

#[cfg(unix)]
#[test]
fn a_joined_machines_lead_wakes_on_its_worker_and_its_shepherd_only_on_the_leads_question() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    let socket = laptop.0.path().join("no-herdr.sock");
    let start: u64 = fakes::own_start().parse().unwrap();
    let lead = serde_json::json!({"lead-alpha-laptop": {
        "name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "session_id": null, "repo": "/",
        "worktree": null, "workspace": "w1", "prompt": "lead", "prompt_sent": true,
        "created": "2026-12-19T09:00:00Z", "role": "lead", "herd": "alpha", "host": "laptop",
        "socket": socket, "process": {"pid": std::process::id(), "start": start},
    }});
    std::fs::create_dir_all(laptop.state()).unwrap();
    std::fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let _hosting = start_hosting(&laptop);
    desktop_record_once(&desktop, "lead-alpha-laptop", |r| r["host"] == "laptop");
    let watch_in_the_lead = || {
        let out = laptop
            .loopherd(&["watch", "--timeout", "30"])
            .env("HERDR_PANE_ID", "w1:p-lead")
            .output()
            .unwrap();
        let text = |bytes| String::from_utf8_lossy(bytes).to_string();
        (text(&out.stdout), text(&out.stderr), out.status.code())
    };
    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!(code, Some(2), "{out}{err}");

    report(&desktop, "question", "which base?");
    let (out, err, code) = watch_in_the_lead();
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("lh-1 question"), "{out}");
    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "1"], "");
    assert_eq!(code, Some(2), "{out}{err}");

    report_of(&laptop, "lead-alpha-laptop", "question", "merge it?");
    let (out, err, code) = laptop.run_loopherd(&["watch", "--timeout", "30"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("lead-alpha-laptop question") && out.contains("merge it?"),
        "{out}"
    );
    assert!(!out.contains("lh-1"), "{out}");
}

/// A `loopherd watch` in `machine`'s lead pane, once it holds the lead's lock, within ten seconds.
fn watching_in_the_lead(machine: &Machine, lead: &str) -> Served {
    let watch = machine
        .loopherd(&["watch"])
        .env("HERDR_PANE_ID", "w1:p-lead")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let watch = Served(watch);
    let lock = machine.state().join(format!("reports/watch-{lead}.lock"));
    let start = Instant::now();
    while !std::fs::File::open(&lock).is_ok_and(|file| !fakes::try_lock(&file)) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no watch holds {}",
            lock.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    watch
}

#[test]
fn a_joined_leads_watch_holds_the_lock_its_machines_status_and_revive_read() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    let name = "lead-alpha-laptop";
    let repo = laptop.0.path().join("r");
    std::fs::create_dir_all(laptop.0.path().join("r-worktrees").join(name)).unwrap();
    std::fs::create_dir(&repo).unwrap();
    let config = laptop.config().join("config.toml");
    let joined = std::fs::read_to_string(&config).unwrap();
    let repos = format!("{joined}\n[repos]\nalpha = {repo:?}\n");
    std::fs::write(&config, repos).unwrap();
    let agents = r#"{"result": {"agents": [{"name": "lead-alpha-laptop", "pane_id": "w1:p-lead", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": {"value": "s-lead"}}]}}"#;
    fakes::executable(
        &laptop.bin().join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"agent list\") echo '{agents}' ;;\n  \"pane read\") echo idle ;;\n  *) exit 1 ;;\nesac\n"
        ),
    );
    let start: u64 = fakes::own_start().parse().unwrap();
    let lead = serde_json::json!({name: {
        "name": name, "pane_id": "w1:p-lead", "session_id": "s-lead", "repo": "/",
        "worktree": null, "workspace": "w1", "prompt": "lead", "prompt_sent": true,
        "created": "2026-12-19T09:00:00Z", "role": "lead", "herd": "alpha", "host": "laptop",
        "socket": laptop.0.path().join("no-herdr.sock"),
        "process": {"pid": std::process::id(), "start": start},
    }});
    let mailbox = laptop.state().join("reports").join(name);
    std::fs::create_dir_all(&mailbox).unwrap();
    std::fs::write(laptop.state().join("ledger.json"), lead.to_string()).unwrap();
    let stop = serde_json::json!({"at": "2026-12-19T10:00:00Z", "kind": "stop", "background": {"shells": 1, "subagents": 0, "other": 0}, "crons": 0});
    std::fs::write(mailbox.join("mailbox.jsonl"), format!("{stop}\n")).unwrap();
    let _hosting = start_hosting(&laptop);
    let revive = || {
        let args = ["revive", "--name", name, "--dry-run"];
        let (out, err, _) = laptop.run_loopherd(&args, "");
        format!("{out}{err}")
    };
    status_line(&laptop, |l| l.contains(name) && l.contains(" stalled "));
    let shown = revive();
    assert!(shown.contains("re-arm"), "{shown}");

    let watch = watching_in_the_lead(&laptop, name);

    status_line(&laptop, |l| l.contains(name) && l.contains(" idle "));
    let shown = revive();
    // The claimed process is this test's, launched with no lead's settings, which the line says first.
    let alive = format!("alive {name} w1:p-lead (");
    assert!(shown.contains(&alive), "{shown}");
    assert!(shown.contains("; watch running)"), "{shown}");
    let second = laptop
        .loopherd(&["watch", "--timeout", "1"])
        .env("HERDR_PANE_ID", "w1:p-lead")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "{err}");
    let holder = format!("another watch (pid {}) holds ", watch.0.id());
    assert!(err.contains(&holder), "{err}");

    drop(watch);
    status_line(&laptop, |l| l.contains(name) && l.contains(" stalled "));
}

/// A laptop joined to a desktop with herds alpha and beta, hosting a lead of
/// each whose handoff no start followed.
struct LaptopWithOverdueLeads {
    laptop: Machine,
    _served: Served,
    _desktop: Machine,
}

const ALPHA_OVERDUE: &str = "lead-alpha-laptop no start after handoff\n";
const BETA_OVERDUE: &str = "lead-beta-laptop no start after handoff\n";

impl LaptopWithOverdueLeads {
    fn new() -> Self {
        let desktop = desktop_with_a_herd();
        let beta = desktop.config().join("herds/beta.toml");
        std::fs::write(beta, "repo = \"/r\"\n").unwrap();
        let (served, url) = serve(&desktop);
        let laptop = Machine::new();
        join_from(&laptop, &desktop, &url);
        once_published(&laptop, &["alpha", "beta"]);
        std::fs::create_dir_all(laptop.state()).unwrap();
        let start: u64 = fakes::own_start().parse().unwrap();
        let lead = |herd: &str| {
            serde_json::json!({
                "name": format!("lead-{herd}-laptop"), "pane_id": format!("w1:p-{herd}"),
                "session_id": null, "repo": "/", "worktree": null, "workspace": "w1",
                "prompt": "lead", "prompt_sent": true, "created": "2026-12-17T09:00:00Z",
                "role": "lead", "herd": herd, "host": "laptop",
                "socket": laptop.0.path().join("no-herdr.sock"),
                "process": {"pid": std::process::id(), "start": start},
            })
        };
        let ledger = serde_json::json!({
            "lead-alpha-laptop": lead("alpha"), "lead-beta-laptop": lead("beta"),
        });
        std::fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
        for name in ["lead-alpha-laptop", "lead-beta-laptop"] {
            report_of(&laptop, name, "handoff", "step 3");
        }
        LaptopWithOverdueLeads {
            laptop,
            _served: served,
            _desktop: desktop,
        }
    }

    fn herd_lock(&self, herd: &str) -> PathBuf {
        let reports = self.laptop.state().join("reports");
        reports.join(format!("herd-watch-{herd}.lock"))
    }

    fn watch(&self, args: &[&str]) -> (String, String, Option<i32>) {
        let mut all = vec!["watch", "--timeout", "5"];
        all.extend(args);
        self.laptop.run_loopherd(&all, "")
    }
}

#[test]
fn a_joined_watch_naming_no_herd_locks_and_asks_of_every_herd_on_the_authority() {
    let joined = LaptopWithOverdueLeads::new();

    let (out, err, code) = joined.watch(&[]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, format!("{ALPHA_OVERDUE}{BETA_OVERDUE}"), "{err}");
    assert!(joined.herd_lock("alpha").exists() && joined.herd_lock("beta").exists());
}

#[test]
fn a_joined_watch_naming_a_herd_locks_and_asks_of_that_one_only() {
    let joined = LaptopWithOverdueLeads::new();

    let (out, err, code) = joined.watch(&["beta"]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, BETA_OVERDUE, "{err}");
    assert!(!joined.herd_lock("alpha").exists());
}

#[cfg(unix)]
#[test]
fn a_joined_leads_own_watch_takes_no_herd_lock_and_asks_nothing() {
    let joined = LaptopWithOverdueLeads::new();

    let out = joined
        .laptop
        .loopherd(&["watch", "--timeout", "1"])
        .env("HERDR_PANE_ID", "w1:p-alpha")
        .output()
        .unwrap();

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{err}");
    assert!(!joined.herd_lock("alpha").exists());
    assert!(!joined.herd_lock("beta").exists());
}

#[cfg(unix)]
#[test]
fn a_joined_watch_leaves_a_herd_another_watch_holds_to_it() {
    let joined = LaptopWithOverdueLeads::new();
    std::fs::create_dir_all(joined.laptop.state().join("reports")).unwrap();
    let held = std::fs::File::create(joined.herd_lock("alpha")).unwrap();
    held.try_lock().unwrap();

    let (out, err, code) = joined.watch(&[]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, BETA_OVERDUE, "{err}");
    assert!(!err.contains("unchecked"), "{err}");
}

#[test]
fn a_joined_watch_warns_of_a_herd_lock_it_cant_take_and_asks_of_the_others() {
    let joined = LaptopWithOverdueLeads::new();
    std::fs::create_dir_all(joined.herd_lock("alpha")).unwrap();

    let (out, err, code) = joined.watch(&[]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, BETA_OVERDUE, "{err}");
    let warning = "loopherd watch: warning: alpha's leads here go unchecked for restarts: ";
    assert!(err.contains(warning), "{err}");
}

#[test]
fn a_joined_watch_warns_of_a_lead_whose_mailbox_it_cant_read_and_asks_of_the_others() {
    let joined = LaptopWithOverdueLeads::new();
    let mailbox = joined
        .laptop
        .state()
        .join("reports/lead-alpha-laptop/mailbox.jsonl");
    std::fs::remove_file(&mailbox).unwrap();
    std::fs::create_dir(&mailbox).unwrap();

    let (out, err, code) = joined.watch(&[]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, BETA_OVERDUE, "{err}");
    let warning = "loopherd watch: warning: lead-alpha-laptop goes unchecked for a restart: ";
    assert!(err.contains(warning), "{err}");
}

#[test]
fn a_joined_watch_whose_no_start_mark_is_a_directory_warns_and_asks_of_every_lead() {
    let joined = LaptopWithOverdueLeads::new();
    let mark = (joined.laptop.state()).join("reports/lead-alpha-laptop.no-start");
    std::fs::create_dir(&mark).unwrap();

    let (out, err, code) = joined.watch(&[]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, format!("{ALPHA_OVERDUE}{BETA_OVERDUE}"), "{err}");
    let warning = "loopherd watch: warning: lead-alpha-laptop's no-start mark is taken as absent: ";
    assert!(err.contains(warning), "{err}");

    let (out, err, code) = joined.watch(&[]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(out, ALPHA_OVERDUE, "beta's was marked asked: {err}");
}

/// loopherd on `laptop` in a sandbox written before it joined, which hides
/// the whole `authority` config dir and leaves the authority's state unwritable.
#[cfg(unix)]
fn in_bwrap_from_before_the_join(laptop: &Machine) -> Option<AsMember<'_>> {
    let mut bwrap = vec!["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"];
    let (config, state) = (laptop.config().join("authority"), laptop.state());
    let (config, state) = (config.to_str().unwrap(), state.to_str().unwrap());
    let shared = laptop.state().join("authority");
    let shared = shared.to_str().unwrap();
    bwrap.extend(["--tmpfs", config, "--bind", state, state]);
    bwrap.extend(["--ro-bind", shared, shared]);
    let bwrap: Vec<String> = bwrap.into_iter().map(String::from).collect();
    let made = Command::new("bwrap").args(&bwrap).arg("true").output();
    if !made.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: bwrap can't make a sandbox here");
        return None;
    }
    Some(Box::new(move |args| {
        let member = laptop.loopherd(args);
        let mut command = Command::new("bwrap");
        command.args(&bwrap).arg("--").arg(member.get_program());
        command.args(member.get_args());
        for (name, value) in member.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
    }))
}

#[cfg(unix)] // no sandbox hides the token on Windows
#[test]
fn a_join_leaves_a_private_herds_sandboxed_lead_and_worker_working() {
    use std::io::Write;
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    let repo = laptop.0.path().join("r");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(laptop.config().join("herds")).unwrap();
    let definition = format!("repo = {repo:?}\n[lead]\nprompt = \"lead\"\n");
    std::fs::write(laptop.config().join("herds/mine.toml"), definition).unwrap();
    std::fs::write(laptop.config().join("config.toml"), "host = \"laptop\"\n").unwrap();
    let agents = r#"{"result": {"agents": [{"name": "lead-mine", "pane_id": "w1:p-lead", "tab_id": "w1:t1", "workspace_id": "w1", "agent_status": "working", "agent_session": {"value": "s-lead"}}, {"name": "my-1", "pane_id": "w1:p-1", "tab_id": "w1:t2", "workspace_id": "w1", "agent_status": "working", "agent_session": {"value": "s-1"}}]}}"#;
    fakes::executable(
        &laptop.bin().join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"agent list\") echo '{agents}' ;;\n  \"agent read\") echo 'running the tests' ;;\n  *) echo '{{\"result\": {{}}}}' ;;\nesac\n"
        ),
    );
    let record = |name: &str, pane: &str, session: &str, role: Value| {
        serde_json::json!({
            "name": name, "pane_id": pane, "session_id": session, "repo": repo,
            "worktree": null, "workspace": "w1", "prompt": "go", "prompt_sent": true,
            "created": "2026-12-19T09:00:00Z", "role": role, "herd": "mine", "host": "laptop",
            "socket": laptop.0.path().join("no-herdr.sock"),
        })
    };
    let ledger = serde_json::json!({
        "lead-mine": record("lead-mine", "w1:p-lead", "s-lead", "lead".into()),
        "my-1": record("my-1", "w1:p-1", "s-1", Value::Null),
    });
    let requests = laptop.state().join("broker/lead-mine/requests");
    std::fs::create_dir_all(&requests).unwrap();
    std::fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    let broker =
        || brokers::Broker::start(laptop.loopherd(&[]), &laptop.config(), "lead-mine", "mine");
    let before_the_join = broker();

    let (said, err, code) = desktop.run(&["pair"], "");
    assert_eq!(code, Some(0), "{err}");
    let (pin, typed) = (pin_in(&said), format!("{}\n", code_in(&said)));
    let (said, err, code) = laptop.run(&["join", &url, "--pin", &pin], &typed);
    assert_eq!(code, Some(0), "{said}{err}");

    let Some(member) = in_bwrap_from_before_the_join(&laptop) else {
        return;
    };
    let run = |pane: &str, args: &[&str], stdin: &str| {
        let mut command = member(args);
        command.env("HERDR_PANE_ID", pane);
        let mut child = (command.stdin(Stdio::piped()).stdout(Stdio::piped()))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(0), "{pane} {args:?}: {err}");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let shared = || {
        let mut files = vec![];
        let mut dirs = vec![laptop.state().join("authority")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                match path.is_dir() {
                    true => dirs.push(path),
                    false => files.push(std::fs::read_to_string(&path).unwrap()),
                }
            }
        }
        files.concat()
    };
    for (pane, member, session) in [
        ("w1:p-1", "my-1", "s-1"),
        ("w1:p-lead", "lead-mine", "s-lead"),
    ] {
        run(pane, &["report", "--kind", "done", "secret-words"], "");
        run(pane, &["handoff"], "step 3\n");
        let handoff = laptop.state().join(format!("handoffs/{member}/handoff.md"));
        assert!(handoff.exists());
        for (hook, event) in [("stop-hook", "Stop"), ("session-hook", "SessionStart")] {
            let input = serde_json::json!({
                "session_id": session, "hook_event_name": event, "stop_hook_active": false,
                "source": "startup", "background_tasks": [], "session_crons": [],
            });
            run(pane, &[hook], &input.to_string());
        }
        let mailbox = laptop
            .state()
            .join(format!("reports/{member}/mailbox.jsonl"));
        let mailbox = std::fs::read_to_string(mailbox).unwrap();
        assert!(mailbox.contains("secret-words"), "{mailbox}");
        assert!(mailbox.contains("\"kind\":\"stop\""), "{mailbox}");
    }
    let read = || run("w1:p-lead", &["read", "my-1"], "");
    assert_eq!(read(), "running the tests\n");
    drop(before_the_join);
    let _after_the_join = broker();
    assert_eq!(read(), "running the tests\n");
    run("w1:p-lead", &["retire", "my-1"], "");
    let ledger = read_json(&laptop.state().join("ledger.json"));
    assert_eq!(ledger["my-1"]["retired"], true);

    let shared = shared();
    assert!(!shared.contains("secret-words"), "{shared}");
    assert!(!shared.contains("my-1"), "{shared}");
}

#[test]
fn a_herd_of_the_authoritys_made_after_one_here_of_its_name_isnt_followed_and_doctor_says_so() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    std::fs::create_dir_all(laptop.config().join("herds")).unwrap();
    let file = laptop.config().join("herds").join("beta.toml");
    std::fs::write(&file, "repo = \"/laptops\"\n").unwrap();
    define(&desktop, "beta");
    let config = config_of(&desktop) + "beta = true\n";
    std::fs::write(desktop.config().join("config.toml"), config).unwrap();

    let start = Instant::now();
    let detail = loop {
        let (out, err, _) = laptop.run_loopherd(&["doctor", "--json"], "");
        let checks: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {err}"));
        let mut all = checks["checks"].as_array().unwrap().iter();
        if let Some(clash) = all.find(|check| check["name"] == "herd beta clash") {
            assert_eq!(clash["status"], "failure");
            break clash["detail"].as_str().unwrap().to_string();
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{out}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(detail.contains(&url), "{detail}");
    assert!(detail.contains(&file.display().to_string()), "{detail}");
    assert!(detail.contains("this machine's own is used"), "{detail}");
    let got = laptop.run_loopherd(&["herd", "get", "beta", "repo"], "");
    assert_eq!(got, ("\"/laptops\"\n".into(), String::new(), Some(0)));
    let (out, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("/laptops") && out.contains("alpha"), "{out}");
    assert_eq!(out.matches("beta  ").count(), 1, "{out}");
}

#[test]
fn reports_naming_members_of_a_private_and_a_followed_herd_reads_each_from_its_own() {
    let desktop = desktop_with_a_herd();
    let ledger = desktop.state().join("ledger.json");
    let mut members = read_json(&ledger);
    members["lh-2"] = members["lh-1"].clone();
    members["lh-2"]["name"] = "lh-2".into();
    std::fs::write(&ledger, members.to_string()).unwrap();
    report_of(&desktop, "lh-2", "done", "nobody asked");
    let (_served, url) = serve(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_line(&laptop, |l| l.contains("lh-2") && l.contains(" working "));
    std::fs::create_dir_all(laptop.config().join("herds")).unwrap();
    std::fs::write(laptop.config().join("herds/mine.toml"), "repo = \"/r\"\n").unwrap();
    for name in ["lh-1", "my-2"] {
        members[name] = members["lh-2"].clone();
        members[name]["name"] = name.into();
        members[name]["herd"] = "mine".into();
        report_of(&laptop, name, "done", &format!("private {name}"));
    }
    members.as_object_mut().unwrap().remove("lh-2");
    std::fs::write(laptop.state().join("ledger.json"), members.to_string()).unwrap();
    status_reaches_the_laptop(&laptop, &["alpha", "mine"]);

    for (names, theirs, mine) in [
        (["alpha/lh-1", "my-2"], "PR #7 is up", "private my-2"),
        (["mine/lh-1", "alpha/lh-2"], "nobody asked", "private lh-1"),
    ] {
        let args = ["reports", names[0], names[1], "--all"];
        let (out, err, code) = laptop.run_loopherd(&args, "");
        assert_eq!(code, Some(0), "{names:?}: {err}");
        for text in [
            "PR #7 is up",
            "nobody asked",
            "private my-2",
            "private lh-1",
        ] {
            let asked = [theirs, mine].contains(&text);
            assert_eq!(out.contains(text), asked, "{names:?} {text}: {out}");
        }
    }
}

/// Waits until `status` on `laptop` lists `herds`, ten seconds at most.
fn status_reaches_the_laptop(laptop: &Machine, herds: &[&str]) {
    let start = Instant::now();
    loop {
        let (out, err, _) = laptop.run_loopherd(&["status"], "");
        if herds.iter().all(|herd| out.contains(herd)) && out.contains("lh-2") {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{out}{err}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `machine`'s herdr showing `members` working and each of `shepherds` in pane `w1:p-<name>`.
fn herdr_with(machine: &Machine, members: &[&str], shepherds: &[&str]) {
    let agent = |name: &str, pane: String, status: &str| {
        serde_json::json!({
            "name": name, "pane_id": pane, "tab_id": "w1:t1", "agent_status": status,
            "agent_session": {"value": format!("s-{name}")},
        })
    };
    let members = members
        .iter()
        .map(|m| agent(m, format!("w1:p-{m}"), "working"));
    let shepherds = shepherds
        .iter()
        .map(|s| agent(s, format!("w1:p-{s}"), "idle"));
    let agents: Vec<Value> = members.chain(shepherds).collect();
    let list = serde_json::json!({"result": {"agents": agents}});
    fakes::executable(
        &machine.bin().join("herdr"),
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"agent list\") echo '{list}' ;;\n  *) exit 1 ;;\nesac\n"
        ),
    );
}

/// A laptop with private herd `mine`, whose member is `my-1`, and shared herd
/// `zeta`, whose member is `z-1`, that follows every herd on `desktop`'s
/// `serve` at `url`, with `rest` ending its `config.toml` and `key` herd `mine`'s file.
fn with_herds_of_its_own(desktop: &Machine, url: &str, rest: &str, key: &str) -> Machine {
    let laptop = Machine::new();
    join_from(&laptop, desktop, url);
    let config = config_of(&laptop);
    std::fs::write(
        laptop.config().join("config.toml"),
        format!("{config}[shared]\nzeta = true\n{rest}"),
    )
    .unwrap();
    std::fs::create_dir_all(laptop.config().join("herds")).unwrap();
    std::fs::create_dir_all(laptop.state()).unwrap();
    for (herd, key) in [("mine", key), ("zeta", "")] {
        let file = laptop.config().join(format!("herds/{herd}.toml"));
        std::fs::write(file, format!("repo = \"/r\"\n{key}")).unwrap();
    }
    let record = |name: &str, herd: &str| {
        serde_json::json!({
            "name": name, "pane_id": format!("w1:p-{name}"), "session_id": format!("s-{name}"),
            "repo": "/r", "worktree": null, "workspace": "w1", "prompt": null,
            "prompt_sent": true, "created": "2026-12-17T00:00:00Z", "herd": herd,
        })
    };
    let ledger = serde_json::json!({"my-1": record("my-1", "mine"), "z-1": record("z-1", "zeta")});
    std::fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    herdr_with(&laptop, &["my-1", "z-1"], &["shepherd", "shepherd-ann"]);
    let settings = laptop.claude().join("settings.json");
    let args = ["install-hook", "--settings", settings.to_str().unwrap()];
    let (out, err, code) = laptop.run_loopherd(&args, "");
    assert_eq!(code, Some(0), "{out}{err}");
    laptop
}

#[test]
fn a_laptop_shares_a_herd_while_it_runs_a_member_of_a_followed_one_and_one_host_does_both() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");
    let config = config_of(&laptop).replace("zeta = true\n", "");
    std::fs::write(laptop.config().join("config.toml"), config).unwrap();
    let path = laptop.state().join("ledger.json");
    let mut ledger = read_json(&path);
    let mut followed = ledger["my-1"].clone();
    for (key, value) in [
        ("name", "pr-7"),
        ("herd", "alpha"),
        ("host", "laptop"),
        ("pane_id", "w1:p-pr-7"),
        ("session_id", "s-pr-7"),
    ] {
        followed[key] = value.into();
    }
    ledger["pr-7"] = followed;
    std::fs::write(&path, ledger.to_string()).unwrap();
    herdr_with(&laptop, &["my-1", "z-1", "pr-7"], &[]);
    let _hosting = start_hosting(&laptop);
    desktop_record_once(&desktop, "pr-7", |r| r["host"] == "laptop");

    let said = share(&laptop, "zeta");

    assert!(said.contains(&format!("shared zeta on {url}")), "{said}");
    let (out, err, _) = laptop.run_loopherd(&["feed", "alpha", "--dry-run"], "");
    assert!(
        logged(&desktop, "alpha").contains("\"verb\":\"feed\""),
        "{out}{err}"
    );
    let (out, err, code) = laptop.run_loopherd(&["retire", "pr-7", "--force"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    desktop_record_once(&desktop, "pr-7", |r| r["retired"] == true);
    let other = Machine::new();
    joined_as("tower", &desktop, &other, &url, true, &["pair"]);
    once_connected(&other, &["pause", "zeta"]);
    assert!(laptop.state().join("paused/zeta").exists());
    assert!(!log_of(&desktop, "mine").exists());
    assert!(!logged(&desktop, "zeta").contains("pr-7"));
    assert!(!logged(&desktop, "alpha").contains("z-1"));
    let (out, _, _) = laptop.run_loopherd(&["doctor", "--json"], "");
    let doctor: Value = serde_json::from_str(&out).unwrap();
    let host = check_named(&doctor, "host");
    assert_eq!(host["status"], "ok", "{host}");
    let detail = host["detail"].as_str().unwrap();
    assert!(detail.contains("publishes zeta"), "{detail}");
}

/// `loopherd watch` with `args` in the pane of `machine`'s shepherd named `shepherd`.
fn watch_as(machine: &Machine, shepherd: &str, args: &[&str]) -> (String, String, Option<i32>) {
    let out = machine
        .loopherd(&[&["watch"], args].concat())
        .env("HERDR_PANE_ID", format!("w1:p-{shepherd}"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8_lossy(bytes).to_string();
    (text(&out.stdout), text(&out.stderr), out.status.code())
}

#[test]
fn one_watch_wakes_on_private_shared_and_followed_herds() {
    let desktop = desktop_with_a_herd();
    let (served, url) = serve(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");
    let watch = |args: &[&str]| watch_as(&laptop, "shepherd", args);
    let (out, err, code) = watch(&["--timeout", "3"]);
    assert_eq!(code, Some(2), "{out}{err}");

    for (machine, member) in [(&laptop, "my-1"), (&laptop, "z-1"), (&desktop, "lh-1")] {
        report_of(machine, member, "question", "which base?");
        let (out, err, code) = watch(&["--timeout", "30"]);
        assert_eq!(code, Some(0), "{member}: {out}{err}");
        assert!(out.contains(&format!("{member} question")), "{out}{err}");
        assert_eq!(out.matches("question").count(), 1, "{out}");
    }
    report_of(&desktop, "lh-1", "question", "and now?");
    let (out, err, code) = watch(&["mine", "alpha", "--timeout", "30"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("lh-1 question"), "{out}");
    let (out, err, code) = watch(&["--timeout", "3"]);
    assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");

    // With the authority down, then up again while the watch runs.
    drop(served);
    report_of(&laptop, "my-1", "question", "still there?");
    let (out, err, code) = watch(&["--timeout", "30"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("my-1 question"), "{out}");
    report_of(&desktop, "lh-1", "question", "back?");
    std::thread::scope(|scope| {
        let mut watching = laptop
            .loopherd(&["watch", "--timeout", "100"])
            .env("HERDR_PANE_ID", "w1:p-shepherd")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = BufReader::new(watching.stderr.take().unwrap());
        let (say, said) = std::sync::mpsc::channel();
        let reading = scope.spawn(move || {
            let lines = stderr.lines().map(|line| line.unwrap());
            lines
                .inspect(|line| drop(say.send(line.clone())))
                .collect::<Vec<_>>()
        });
        // However slowly this system refuses a connection to a closed port.
        let unwatched = "the followed herds go unwatched until the authority answers";
        let until = Instant::now() + Duration::from_secs(60);
        while !(said.recv_timeout(until.saturating_duration_since(Instant::now())))
            .is_ok_and(|line| line.contains(unwatched))
        {
            if Instant::now() >= until || watching.try_wait().unwrap().is_some() {
                let _ = watching.kill();
                panic!("no warning: {:?}", reading.join().unwrap());
            }
        }
        let listen = url.trim_start_matches("https://");
        let (_served, _) = serve_on(&desktop, listen);
        let out = watching.wait_with_output().unwrap();
        let (out, code) = (String::from_utf8_lossy(&out.stdout), out.status.code());
        let err = reading.join().unwrap().join("\n");
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(out.contains("lh-1 question"), "{out}");
        assert_eq!(err.matches(unwatched).count(), 1, "{err}");
    });
}

#[test]
fn a_joined_machines_watch_prints_no_earlier_lines_of_a_herd_someone_else_keeps() {
    let desktop = desktop_with_a_herd();
    let herds = desktop.config().join("herds");
    std::fs::write(herds.join("beta.toml"), "repo = \"/r\"\nkeeper = \"bob\"\n").unwrap();
    std::fs::write(herds.join("gamma.toml"), "repo = \"/r\"\n").unwrap();
    let (served, url) = serve(&desktop);
    let (_, err, code) = desktop.run(&["pair", "--person", "bob"], "");
    assert_eq!(code, Some(0), "{err}");
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    status_once(&laptop, "working");
    once_published(&laptop, &["alpha", "beta", "gamma"]);
    drop(served);
    let sent = |herd: &str, hour: &str, text: &str| {
        let message = serde_json::json!({
            "kind": "shepherd.message", "from": "dana", "at": format!("2026-12-21T{hour}:00:00Z"),
            "about": null, "text": text,
        });
        logged_unserved_in(herd, &desktop, "authority:shepherd-message-1", message)
    };
    for (herd, text) in [("alpha", "feed it"), ("beta", "for bob's shepherd")] {
        let seq = sent(herd, "09", text);
        let read =
            serde_json::json!({"kind": "shepherd.claimed", "message": seq, "host": "desktop"});
        logged_unserved_in(herd, &desktop, "authority:shepherd-claimed-1", read);
    }
    let seq = sent("gamma", "10", "what needs me?");
    let (_served, _) = serve_on(&desktop, url.trim_start_matches("https://"));

    // An earlier wake may hold lh-1's report alone.
    let message = format!("phone message gamma/{seq} from dana");
    let (out, err, _) =
        std::iter::repeat_with(|| watch_as(&laptop, "shepherd", &["--timeout", "20"]))
            .take(3)
            .find(|(out, ..)| out.contains(&message))
            .expect("a watch prints the message");

    assert!(
        out.contains("dana, 2026-12-21 09:00 UTC: feed it\n"),
        "{out}{err}"
    );
    assert!(!out.contains("for bob's shepherd"), "{out}{err}");
}

/// The laptop's own herd is private and drained, so only the followed one is listened to.
#[test]
fn a_drained_shepherds_watch_still_prints_a_followed_herds_phone_message() {
    let desktop = desktop_with_a_herd();
    std::fs::write(desktop.state().join("ledger.json"), "{}").unwrap();
    let (served, url) = serve(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");
    once_published(&laptop, &["alpha"]);
    let config = config_of(&laptop).replace("zeta = true\n", "");
    std::fs::write(laptop.config().join("config.toml"), config).unwrap();
    let lead = serde_json::json!({
        "name": "lead-mine", "pane_id": "w1:p-lead-mine", "session_id": "s-lead-mine",
        "repo": "/r", "worktree": null, "workspace": "w1", "prompt": null, "role": "lead",
        "prompt_sent": true, "created": "2026-12-17T00:00:00Z", "herd": "mine",
    });
    let ledger = serde_json::json!({"lead-mine": lead});
    std::fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    herdr_with(&laptop, &[], &["shepherd", "lead-mine"]);
    let (out, err, code) = laptop.run_loopherd(&["pause", "mine"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let watch = |timeout: &str| watch_as(&laptop, "shepherd", &["--timeout", timeout]);

    // No broker runs for its lead, which one watch may say first.
    let said: Vec<_> = std::iter::repeat_with(|| watch("20")).take(2).collect();
    let drains = |(out, ..): &&(String, String, Option<i32>)| out.contains("all drained");
    assert_eq!(said.iter().filter(drains).count(), 1, "{said:?}");
    let (out, err, code) = watch("5");
    assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");

    drop(served);
    let message = serde_json::json!({
        "kind": "shepherd.message", "from": "dana", "at": "2026-12-21T10:00:00Z",
        "about": "alpha", "text": "what needs me?",
    });
    let seq = logged_unserved(&desktop, "authority:shepherd-message-1", message);
    let (_served, _) = serve_on(&desktop, url.trim_start_matches("https://"));
    let (out, err, code) = watch("30");
    assert_eq!(code, Some(0), "{out}{err}");
    let message = format!("phone message alpha/{seq} from dana");
    assert!(out.contains(&message), "{out}{err}");
}

/// The only followed herd is another shepherd's, so ann has nothing to wait for.
#[test]
fn a_private_shepherds_watch_says_all_drained_at_once_whatever_the_joined_authority_does() {
    let desktop = desktop_with_a_herd();
    std::fs::write(desktop.state().join("ledger.json"), "{}").unwrap();
    let (served, url) = serve(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "", "shepherd = \"ann\"\n");
    once_published(&laptop, &["alpha"]);
    let config = config_of(&laptop).replace("zeta = true\n", "");
    std::fs::write(laptop.config().join("config.toml"), config).unwrap();
    let lead = serde_json::json!({
        "name": "lead-mine", "pane_id": "w1:p-lead-mine", "session_id": "s-lead-mine",
        "repo": "/r", "worktree": null, "workspace": "w1", "prompt": null, "role": "lead",
        "prompt_sent": true, "created": "2026-12-17T00:00:00Z", "herd": "mine",
    });
    let ledger = serde_json::json!({"lead-mine": lead});
    std::fs::write(laptop.state().join("ledger.json"), ledger.to_string()).unwrap();
    herdr_with(&laptop, &[], &["shepherd", "shepherd-ann", "lead-mine"]);
    for args in [["pause", "mine"].as_slice(), &["herds"]] {
        let (out, err, code) = laptop.run_loopherd(args, "");
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
    }
    // With no time to wait, a watch that waits for anything says nothing.
    let at_once = |authority: &str| {
        for _ in 0..3 {
            let (out, err, code) = watch_as(&laptop, "shepherd-ann", &["--timeout", "0"]);
            assert_eq!(
                (out.as_str(), code),
                ("all drained\n", Some(0)),
                "{authority}: {err}"
            );
        }
    };

    at_once("up");
    drop(served);
    at_once("refusing");
    let _hangs = std::net::TcpListener::bind(url.trim_start_matches("https://")).unwrap();
    at_once("hanging");
}

#[test]
fn two_shepherds_on_one_machine_never_both_read_a_herd_of_any_kind() {
    let desktop = desktop_with_a_herd();
    let file = |herd: &str, key: &str| {
        let file = desktop.config().join(format!("herds/{herd}.toml"));
        std::fs::write(file, format!("repo = \"/r\"\n{key}")).unwrap();
    };
    file("beta", "shepherd = \"ann\"\n");
    file("gamma", "shepherd = \"ann\"\n");
    let mut ledger = read_json(&desktop.state().join("ledger.json"));
    for (name, herd) in [("b-1", "beta"), ("g-1", "gamma")] {
        let mut record = ledger["lh-1"].clone();
        record["name"] = name.into();
        record["herd"] = herd.into();
        record["pane_id"] = format!("w1:p-{name}").into();
        ledger[name] = record;
    }
    std::fs::write(desktop.state().join("ledger.json"), ledger.to_string()).unwrap();
    let (_served, url) = serve(&desktop);
    // `mine` is ann's by its file, `zeta` the default's; of the followed ones,
    // `alpha` is the default's and `beta` ann's by their files, and `gamma`
    // the default's by this machine's config.toml alone.
    let laptop = with_herds_of_its_own(
        &desktop,
        &url,
        "[shepherds]\ngamma = \"shepherd\"\n",
        "shepherd = \"ann\"\n",
    );
    let shepherds = ["shepherd", "shepherd-ann"];
    for shepherd in shepherds {
        let (out, err, code) = watch_as(&laptop, shepherd, &["--timeout", "3"]);
        assert_eq!(code, Some(2), "{shepherd}: {out}{err}");
    }

    let members = ["my-1", "z-1", "lh-1", "b-1", "g-1"];
    for member in members {
        let machine = match member {
            "my-1" | "z-1" => &laptop,
            _ => &desktop,
        };
        report_of(machine, member, "question", "which base?");
    }
    let laptop = &laptop;
    let read = std::thread::scope(|scope| {
        let watches = shepherds.map(|shepherd| {
            scope.spawn(move || {
                let mut read = String::new();
                loop {
                    let (out, err, code) = watch_as(laptop, shepherd, &["--timeout", "6"]);
                    read += &out;
                    match code {
                        Some(0) => {}
                        Some(2) => return read,
                        _ => panic!("{shepherd}: {out}{err}"),
                    }
                }
            })
        });
        watches.map(|watch| watch.join().unwrap())
    });
    let asked = |read: &str| -> Vec<&str> {
        let asked = members.iter().copied();
        asked
            .filter(|m| read.contains(&format!("{m} question")))
            .collect()
    };
    assert_eq!(asked(&read[0]), ["z-1", "lh-1", "g-1"], "{}", read[0]);
    assert_eq!(asked(&read[1]), ["my-1", "b-1"], "{}", read[1]);

    for herds in [&["beta"][..], &["zeta", "beta"], &["mine"]] {
        let args = [herds, &["--timeout", "1"]].concat();
        let (out, err, code) = watch_as(laptop, "shepherd", &args);
        assert_eq!((out.as_str(), code), ("", Some(1)), "{herds:?}: {err}");
        let refused = "is shepherd-ann's, so shepherd's watch can't read it";
        assert!(err.contains(refused), "{herds:?}: {err}");
    }
}

#[test]
fn a_shepherds_watch_leaves_a_shared_herd_to_its_keeper_but_no_private_one() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let (_, err, code) = desktop.run(&["pair", "--person", "alice"], "");
    assert_eq!(code, Some(0), "{err}");
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");
    let kept = format!(
        "repo = {:?}\nkeeper = \"alice\"\n[template.card]\nparams = [\"n\"]\nname = \"x-{{n}}\"\n\
         prompt = \"go\"\nmerged = \"true\"\n[queue]\ntemplate = \"card\"\nsource = \"echo 9\"\nmax = 2\n",
        laptop.config()
    );
    for herd in ["mine", "zeta"] {
        std::fs::write(laptop.config().join(format!("herds/{herd}.toml")), &kept).unwrap();
    }
    let ledger = laptop.state().join("ledger.json");
    let mut members = read_json(&ledger);
    for member in ["my-1", "z-1"] {
        members[member]["template"] = "card".into();
        members[member]["params"] = serde_json::json!({"n": "1"});
    }
    std::fs::write(&ledger, members.to_string()).unwrap();
    // Reads the authority's people, whom the watch looks the keeper up among.
    let (herds, err, _) = laptop.run_loopherd(&["herds"], "");
    assert!(herds.contains("keeper alice"), "{herds}{err}");

    let mut said = String::new();
    while !(said.contains("my-1 merged") && said.contains("z-1 merged")) {
        let (out, err, code) = watch_as(&laptop, "shepherd", &["--timeout", "20"]);
        assert_eq!(code, Some(0), "{said}{out}{err}");
        said += &out;
    }

    let lines: Vec<&str> = said.lines().filter(|l| l.contains(" merged")).collect();
    assert!(lines.contains(&"my-1 merged"), "{said}");
    assert!(lines.contains(&"z-1 merged (keeper: alice)"), "{said}");
}

#[test]
fn a_shared_herds_unanswered_phone_message_holds_up_none_to_a_followed_herd() {
    let desktop = desktop_with_a_herd();
    let (served, url) = serve(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");
    let hosting = start_hosting(&laptop);
    let start = Instant::now();
    while !desktop.state().join("authority/log/zeta.journal").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "zeta isn't published"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // With no `loopherd host` for herd zeta, its claims go unanswered.
    drop(hosting);
    let listen = listen_address(&url);
    let message = |herd: &str| {
        let message = serde_json::json!({
            "kind": "shepherd.message", "from": "dana", "at": "2026-12-21T10:00:00Z",
            "about": herd, "text": format!("what needs me in {herd}?"),
        });
        let id = format!("authority:shepherd-message-{herd}");
        logged_unserved_in(herd, &desktop, &id, message);
    };
    drop(served);
    message("zeta");
    let (served, _) = serve_on(&desktop, listen);
    let (out, err, code) = watch_as(&laptop, "shepherd", &["--timeout", "8"]);
    assert_eq!((out.as_str(), code), ("", Some(2)), "{err}");
    drop(served);
    message("alpha");
    let (_served, _) = serve_on(&desktop, listen);

    let (out, err, code) = watch_as(&laptop, "shepherd", &["--timeout", "40"]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("what needs me in alpha?"), "{out}{err}");
}

#[test]
fn a_message_to_a_followed_herd_config_toml_gives_another_shepherd_is_theirs_to_answer() {
    let desktop = desktop_with_a_herd();
    let (served, url) = serve(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "[shepherds]\nalpha = \"ann\"\n", "");
    once_published(&laptop, &["alpha"]);
    let listen = listen_address(&url);
    drop(served);
    let message = serde_json::json!({
        "kind": "shepherd.message", "from": "dana", "at": "2026-12-21T10:00:00Z",
        "about": "alpha", "text": "what needs me in alpha?",
    });
    let id = "authority:shepherd-message-alpha";
    let seq = logged_unserved_in("alpha", &desktop, id, message);
    let (_served, _) = serve_on(&desktop, listen);

    let (out, err, code) = watch_as(&laptop, "shepherd-ann", &["--timeout", "40"]);

    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("what needs me in alpha?"), "{out}{err}");
    let reply_as = |shepherd: &str| {
        let to = format!("alpha/{seq}");
        let out = laptop
            .loopherd(&["shepherd", "reply", &to, "nothing"])
            .env("HERDR_PANE_ID", format!("w1:p-{shepherd}"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).to_string();
        (said, out.status.success())
    };
    let (err, replied) = reply_as("shepherd");
    assert!(!replied, "{err}");
    assert!(
        err.contains("alpha is shepherd-ann's, not shepherd's"),
        "{err}"
    );
    let (err, replied) = reply_as("shepherd-ann");
    assert!(replied, "{err}");
}

#[test]
fn on_the_old_authority_form_a_private_herd_is_acted_on_and_untold_kinds_named_while_its_down() {
    let desktop = Machine::new();
    let (served, url) = serve(&desktop);
    let (_, err, code) = desktop.run(&["pair", "--person", "alice"], "");
    assert_eq!(code, Some(0), "{err}");
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");
    let kept = format!(
        "repo = {:?}\nkeeper = \"alice\"\n[template.card]\nparams = [\"n\"]\nname = \"x-{{n}}\"\n\
         prompt = \"go\"\nmerged = \"true\"\n[queue]\ntemplate = \"card\"\nsource = \"echo 9\"\nmax = 2\n",
        laptop.config()
    );
    std::fs::write(laptop.config().join("herds/mine.toml"), &kept).unwrap();
    let ledger = laptop.state().join("ledger.json");
    let mut members = read_json(&ledger);
    members["my-1"]["template"] = "card".into();
    members["my-1"]["params"] = serde_json::json!({"n": "1"});
    std::fs::write(&ledger, members.to_string()).unwrap();
    let old_form = format!("host = \"laptop\"\n[authority]\nurl = {url:?}\n");
    std::fs::write(laptop.config().join("config.toml"), old_form).unwrap();
    // Asks the authority about each herd here, and reads its people.
    let (herds, err, code) = laptop.run_loopherd(&["herds"], "");
    assert_eq!(code, Some(0), "{herds}{err}");
    drop(served);

    let start = Instant::now();
    let mut said = String::new();
    while !said.contains("my-1 merged") {
        assert!(start.elapsed() < Duration::from_secs(60), "{said}");
        let (out, err, _) = watch_as(&laptop, "shepherd", &["--timeout", "10"]);
        said += &(out + &err);
    }

    assert!(said.lines().any(|line| line == "my-1 merged"), "{said}");
    let untold = "can't tell whether this machine shares mine, zeta: ";
    let (_, err, _) = laptop.run_loopherd(&["status"], "");
    assert!(err.contains(untold), "{err}");
    let (out, _, _) = laptop.run_loopherd(&["herds"], "");
    assert!(out.contains(untold), "{out}");
}

/// A desktop serving herds `alpha`, `beta` and `gamma`, `alpha` with member `lh-1`.
fn desktop_with_three_herds() -> (Machine, Served, String) {
    let desktop = desktop_with_a_herd();
    for herd in ["alpha", "beta", "gamma"] {
        std::fs::write(
            desktop.config().join(format!("herds/{herd}.toml")),
            "repo = \"/r\"\n",
        )
        .unwrap();
    }
    let (served, url) = serve(&desktop);
    let start = Instant::now();
    while !["alpha", "beta", "gamma"]
        .iter()
        .all(|herd| log_of(&desktop, herd).exists())
    {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(50));
    }
    (desktop, served, url)
}

/// The `follow` line of `machine`'s `config.toml`.
fn follow_line(machine: &Machine) -> Option<String> {
    let config = config_of(machine);
    let mut lines = config.lines();
    lines
        .find(|line| line.starts_with("follow"))
        .map(Into::into)
}

#[test]
fn unfollow_leaves_a_herd_out_of_every_listing_and_follow_takes_it_back() {
    let (desktop, _served, url) = desktop_with_three_herds();
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    assert_eq!(follow_line(&laptop), None);
    // The list of herds shared on another authority, which counts for nothing here.
    let config = laptop.config().join("config.toml");
    let joined = std::fs::read_to_string(&config).unwrap();
    let listed = "\n[shared]\nalpha = true\n";
    std::fs::write(&config, format!("shared_on = \"serve\"\n{joined}{listed}")).unwrap();
    let list_kept = || {
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            text.starts_with("shared_on = \"serve\"\n") && text.ends_with(listed),
            "{text}"
        );
    };

    let (out, err, code) = laptop.run(&["unfollow", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("unfollowed alpha"), "{out}");
    assert!(out.contains("beta, gamma"), "{out}");
    assert_eq!(
        follow_line(&laptop).as_deref(),
        Some("follow = [\"beta\", \"gamma\"]")
    );
    for args in [&["herds"][..], &["status"], &["reports", "--all"]] {
        let (out, err, code) = laptop.run_loopherd(args, "");
        assert_eq!(code, Some(0), "{args:?}: {out}{err}");
        let shown = format!("{out}{err}");
        assert!(
            !shown.contains("alpha") && !shown.contains("lh-1"),
            "{args:?}: {shown}"
        );
    }
    for args in [
        &["lead", "alpha"][..],
        &["feed", "alpha"],
        &["add", "alpha", "pr", "7"],
        &["pause", "alpha"],
        &["watch", "alpha", "--timeout", "1"],
    ] {
        let (out, err, code) = laptop.run_loopherd(args, "");
        assert_eq!(code, Some(1), "{args:?}: {out}{err}");
        let refused = "this machine doesn't follow a herd alpha";
        assert!(err.contains(refused), "{args:?}: {out}{err}");
    }

    let (_, err, code) = laptop.run(&["unfollow", "alpha"], "");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("doesn't follow a herd alpha"), "{err}");

    let (out, err, code) = laptop.run(&["follow", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(
        follow_line(&laptop).as_deref(),
        Some("follow = [\"beta\", \"gamma\", \"alpha\"]")
    );
    list_kept();
    let (out, err, _) = laptop.run_loopherd(&["reports", "--all"], "");
    assert!(out.contains("PR #7 is up"), "{out}{err}");
}

#[test]
fn join_says_which_herds_it_follows_and_how_to_leave_one_out_unless_told_which() {
    let (desktop, _served, url) = desktop_with_three_herds();
    let pairing = |laptop: &Machine, device: &str, more: &[&str]| {
        let (said, err, code) = desktop.run(&["pair"], "");
        assert_eq!(code, Some(0), "{err}");
        let pin = pin_in(&said);
        let mut args = vec!["join", &url, "--device", device, "--pin", &pin];
        args.extend(more);
        laptop.run(&args, &format!("{}\n", code_in(&said)))
    };

    let laptop = Machine::new();
    let (out, err, code) = pairing(&laptop, "all", &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    let said = "this machine follows alpha, beta, gamma; to leave one out, run `loopherd \
                authority unfollow <herd>`\n";
    assert!(out.ends_with(said), "{out}");
    assert_eq!(follow_line(&laptop), None);

    let picky = Machine::new();
    let (out, err, code) = pairing(&picky, "picky", &["--follow", "gamma", "--follow", "alpha"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.ends_with("this machine follows alpha, gamma\n"),
        "{out}"
    );
    let line = follow_line(&picky);
    assert_eq!(line.as_deref(), Some("follow = [\"alpha\", \"gamma\"]"));
    let (out, _, _) = picky.run_loopherd(&["herds"], "");
    assert!(!out.contains("beta"), "{out}");

    // A herd of this machine's own isn't one it follows, and can't be picked.
    let owner = Machine::new();
    std::fs::create_dir_all(owner.config().join("herds")).unwrap();
    define(&owner, "mine");
    let (out, err, code) = pairing(&owner, "owner", &["--follow", "mine"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("has a herd mine of its own"), "{err}");
    assert!(!out.contains("pairing code"), "{out}");
    assert!(!owner.config().join("config.toml").exists());
    let (out, err, code) = pairing(&owner, "owner", &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.ends_with(said), "{out}");
}

#[test]
fn a_running_host_lets_go_of_an_unfollowed_herd_so_requests_to_it_there_are_refused() {
    let (desktop, _served, url) = desktop_with_three_herds();
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);
    fakes::executable(
        &laptop.bin().join("herdr"),
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"status server\") echo '{\"status\": \"running\"}' ;;\n  \"agent list\") echo '{\"result\": {\"agents\": []}}' ;;\n  *) exit 1 ;;\nesac\n",
    );
    let _hosting = start_hosting(&laptop);
    let add = |herd: &str| {
        let args = ["add", herd, "pr", "7", "--host", "laptop"];
        let (out, err, code) = desktop.run_loopherd(&args, "");
        assert_ne!(code, Some(0), "{out}{err}");
        out + &err
    };
    let gone = "host laptop is not connected";
    let until = |herd: &str, connected: bool| {
        let start = Instant::now();
        loop {
            let said = add(herd);
            if said.contains(gone) != connected {
                return said;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "{herd}: {said}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    until("alpha", true);
    until("beta", true);

    let (out, err, code) = laptop.run(&["unfollow", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");

    until("alpha", false);
    assert!(!add("beta").contains(gone));
    let ledger = std::fs::read_to_string(laptop.state().join("ledger.json")).unwrap_or_default();
    assert!(!ledger.contains("pr-7"), "{ledger}");

    let (out, err, code) = laptop.run(&["follow", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    until("alpha", true);
}

/// Makes `repo` in `machine`'s folder a repo with a commit, and its own origin so that
/// nothing leaves this machine; returns what runs `init --herd <herd>` in it.
fn init_in_a_repo(machine: &Machine) -> impl Fn(&str) -> (String, String, Option<i32>) + '_ {
    let repo = machine.0.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let commit = "-c user.name=t -c user.email=t@example.com commit -q --allow-empty -m made";
    for args in ["init -q", commit, "remote add origin .", "fetch -q origin"] {
        let args = args.split(' ');
        let made = Command::new("git").args(args).current_dir(&repo).status();
        assert!(made.unwrap().success());
    }
    move |herd| {
        let args = ["init", "--herd", herd, "--no-github", "--tracker", "local"];
        let args = [&args[..], &["--check", "true"]].concat();
        let init = machine.loopherd(&args).current_dir(&repo).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
        (text(&init.stdout), text(&init.stderr), init.status.code())
    }
}

#[test]
fn a_shared_herds_old_name_can_be_used_again_here_and_a_followed_ones_cant() {
    let desktop = Machine::new();
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let hosting = hosting_on(&laptop, &desktop, &url);
    let other = Machine::new();
    std::fs::create_dir_all(other.config().join("herds")).unwrap();
    define(&other, "mine");
    join_from(&other, &desktop, &url);
    // Before it ever synced, so only the authority's list tells.
    let (_, err, code) = other.run_loopherd(&["herd", "rename", "mine", "alpha"], "");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("this machine follows a herd alpha"), "{err}");

    drop(hosting);
    let renamed = |old: &str, new: &str| {
        let (out, err, code) = laptop.run_loopherd(&["herd", "rename", old, new], "");
        assert_eq!(code, Some(0), "{old} to {new}: {out}{err}");
    };
    renamed("alpha", "gamma");
    renamed("gamma", "alpha");

    // Once its host synced the old name too, as a herd gone.
    let _hosting = start_hosting(&laptop);
    renamed("alpha", "gamma");
    let cursors = laptop.state().join("authority/cursors");
    let synced = || {
        let places = std::fs::read_dir(&cursors).into_iter().flatten();
        places
            .flatten()
            .any(|place| place.path().join("alpha").exists())
    };
    let start = Instant::now();
    while !synced() {
        assert!(start.elapsed() < Duration::from_secs(20), "never synced");
        std::thread::sleep(Duration::from_millis(50));
    }
    renamed("gamma", "alpha");
    let (out, err, code) = laptop.run_loopherd(&["herd", "remove", "alpha"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    let (out, err, code) = init_in_a_repo(&laptop)("alpha");
    assert_eq!(code, Some(0), "{out}{err}");
    let private = "alpha is private to this machine; `loopherd herd share alpha` publishes it to";
    assert!(out.contains(private), "{out}");
}

#[test]
fn a_conversion_leaves_out_a_herd_another_device_publishes_and_says_to_rename_it() {
    let desktop = Machine::new();
    // What the device tower published, before this `serve` started.
    let logs = log_of(&desktop, "beta").parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&logs).unwrap();
    let defined =
        serde_json::json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
    let line = serde_json::json!({"write_id": "tower-adopt-1", "body": defined});
    for herd in ["beta", "gamma"] {
        std::fs::write(log_of(&desktop, herd), format!("{line}\n")).unwrap();
    }
    let (_served, url) = serve(&desktop);
    let laptop = desktop_with_a_herd();
    set_up_before_sharing(&laptop, &desktop, &url);

    let (_hosting, said) = hosting_until(&laptop, "sharing herds of this machine's");

    assert!(said.contains("alpha = true"), "{said}");
    assert!(said.contains("tower publishes a herd beta"), "{said}");
    let rename = "`loopherd herd rename beta <name>`";
    assert!(said.contains(rename), "{said}");
    assert!(!said.contains("herd share beta`"), "{said}");
    let config = config_of(&laptop);
    let shared = config.split_once("[shared]\n").unwrap().1;
    assert_eq!(shared.trim(), "alpha = true", "{config}");

    std::fs::remove_file(laptop.state().join("ledger.json")).unwrap();
    let (out, err, code) = laptop.run_loopherd(&["herd", "rename", "alpha", "gamma"], "");
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("tower publishes a herd gamma"), "{err}");
    assert!(laptop.config().join("herds/alpha.toml").exists());
}

/// Herds `beta` and `gamma` of `desktop`'s, private so far, each with a member
/// whose mailbox holds a report from before.
fn with_two_private_herds(desktop: &Machine) {
    let path = desktop.state().join("ledger.json");
    let mut ledger = read_json(&path);
    for (herd, member) in [("beta", "b-1"), ("gamma", "g-1")] {
        define(desktop, herd);
        let mut record = ledger["lh-1"].clone();
        for (key, value) in [("name", member), ("herd", herd), ("session_id", member)] {
            record[key] = value.into();
        }
        record["pane_id"] = format!("w1:p-{member}").into();
        ledger[member] = record;
        report_of(desktop, member, "question", "from before the share?");
    }
    std::fs::write(&path, ledger.to_string()).unwrap();
}

/// Whether a watch on `machine` holds `herd`'s lock, asked with a shared lock,
/// which a watch taking it then waits out.
fn herd_watched(machine: &Machine, herd: &str) -> bool {
    let lock = format!("reports/herd-watch-{herd}.lock");
    let held = |file: std::fs::File| {
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    };
    std::fs::File::open(machine.state().join(lock)).is_ok_and(held)
}

/// Waits until `done`, for the minute a watch has to take up a herd.
fn within_a_minute(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `laptop`'s watch, which follows all of `desktop`'s herds but `gamma`, as
/// `gamma`, another shepherd's `anns` and `beta` are shared while it waits.
fn takes_up_beta_alone(desktop: &Machine, laptop: &Machine) {
    let config = config_of(laptop);
    let follow = format!("follow = [\"alpha\", \"anns\", \"beta\"]\n{config}");
    std::fs::write(laptop.config().join("config.toml"), follow).unwrap();
    let watching = laptop
        .loopherd(&["watch", "--timeout", "150"])
        .env("HERDR_PANE_ID", "w1:p-shepherd")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut watching = Served(watching);
    within_a_minute("alpha unwatched", || herd_watched(laptop, "alpha"));
    assert!(!herd_watched(laptop, "beta"));

    let anns = desktop.config().join("herds/anns.toml");
    std::fs::write(anns, "repo = \"/r\"\nshepherd = \"ann\"\n").unwrap();
    share(desktop, "gamma");
    share(desktop, "anns");
    share(desktop, "beta");
    within_a_minute("beta unwatched", || herd_watched(laptop, "beta"));

    assert!(herd_watched(laptop, "alpha"));
    assert!(!herd_watched(laptop, "gamma"));
    assert!(!herd_watched(laptop, "anns"));
    report_of(desktop, "g-1", "question", "gamma's?");
    within_a_minute("g-1 unpublished", || {
        logged(desktop, "gamma").contains("gamma's?")
    });
    report_of(desktop, "b-1", "question", "which base?");
    let (mut out, mut err) = (String::new(), String::new());
    let (stdout, stderr) = (watching.0.stdout.take(), watching.0.stderr.take());
    stdout.unwrap().read_to_string(&mut out).unwrap();
    stderr.unwrap().read_to_string(&mut err).unwrap();
    assert_eq!(watching.0.wait().unwrap().code(), Some(0), "{out}{err}");
    assert!(
        out.contains("b-1 question") && out.contains("which base?"),
        "{out}{err}"
    );
    assert_eq!(out.matches("question").count(), 1, "{out}{err}");
}

#[test]
fn a_waiting_joined_watch_takes_up_a_herd_shared_since_and_none_outside_follow() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    with_two_private_herds(&desktop);
    let laptop = Machine::new();
    join_from(&laptop, &desktop, &url);

    takes_up_beta_alone(&desktop, &laptop);
}

#[test]
fn a_waiting_watch_of_a_machine_with_its_own_herds_takes_up_a_followed_one_shared_since() {
    let desktop = desktop_with_a_herd();
    let (_served, url) = serve(&desktop);
    with_two_private_herds(&desktop);
    let laptop = with_herds_of_its_own(&desktop, &url, "", "");

    takes_up_beta_alone(&desktop, &laptop);
}
