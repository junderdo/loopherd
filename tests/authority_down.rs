//! `loopherd feed` and `doctor` while the authority a machine feeds through is down.

mod brokers;
mod fakes;
mod no_herdr;

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use brokers::Broker;
use fakes::HERDR;
use serde_json::{Value, json};

const NO_AGENTS: &str = r#"{"result": {"agents": []}}"#;

const DOWN: &str = "warning: the authority is down, so names were checked in this machine's own \
                    log; start `loopherd authority serve`";

/// An address nothing answers and that refuses nothing: TEST-NET-1 (RFC 5737).
const DROPS: &str = "https://192.0.2.1:7443";

/// The URL of an address that hangs up on whoever connects. A port nothing
/// listens on can't stand in: WSL2's mirrored networking drops the connection.
fn hangs_up() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || listener.incoming().for_each(drop));
    url
}

const LISTENS: &str = "host = \"desk\"\nshared_on = \"serve\"\n[authority]\nlisten = [\"127.0.0.1:7443\"]\n[shared]\nalpha = true\n";

/// A machine whose herd `alpha` queues the tasks `1` and `2`, with herdr faked.
struct Machine {
    root: tempfile::TempDir,
}

impl Machine {
    fn new(config_toml: &str) -> Machine {
        let machine = Machine {
            root: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(machine.config().join("authority")).unwrap();
        fs::create_dir_all(machine.config().join("herds")).unwrap();
        fs::create_dir_all(machine.root.path().join("bin")).unwrap();
        fs::write(machine.config().join("config.toml"), config_toml).unwrap();
        fakes::executable(&machine.root.path().join("bin/herdr"), HERDR);
        let repo = machine.root.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let repo = repo.display().to_string().replace('\\', "/");
        let herd = format!(
            "repo = {repo:?}\nworkspace = \"ws\"\n[template.pr]\nparams = [\"n\"]\n\
             prompt = \"work on pr {{n}}\"\n[queue]\ntemplate = \"pr\"\n\
             source = \"echo 1; echo 2\"\nmax = 2\n[worker]\nsandbox = \"off\"\n"
        );
        fs::write(machine.config().join("herds/alpha.toml"), herd).unwrap();
        machine
    }

    /// Keeps a pairing with the authority at `url` in `file`.
    fn pair(&self, file: &str, url: &str) {
        let pairing = json!({"url": url, "device": "desk", "token": "t", "pin": "00".repeat(32)});
        let path = self.config().join("authority").join(file);
        fs::write(path, pairing.to_string()).unwrap();
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state/loopherd")
    }

    fn loopherd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        command
            .env_clear()
            .envs(fakes::base_env())
            .env("HOME", self.root.path())
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("HERDR_SOCKET_PATH", "/run/desk/herdr.sock")
            .env("PATH", fakes::path_with([self.root.path().join("bin")]));
        command
    }

    fn feed(&self) -> Output {
        self.loopherd().args(["feed", "alpha"]).output().unwrap()
    }

    /// Feeds from the pane of `lead`, recorded here with `host`, through its broker.
    fn feed_as_lead(&self, lead: &str, host: Value) -> Output {
        fs::create_dir_all(self.state()).unwrap();
        let record = json!({lead: {
            "name": lead, "pane_id": "w1:p-lead", "session_id": null, "repo": "/",
            "worktree": null, "workspace": "w1", "prompt": "lead", "prompt_sent": true,
            "created": "2026-12-19T09:00:00Z", "role": "lead", "herd": "alpha", "host": host,
            "socket": "/run/desk/herdr.sock",
        }});
        fs::write(self.state().join("ledger.json"), record.to_string()).unwrap();
        let agents = json!({"result": {"agents": [{
            "name": lead, "pane_id": "w1:p-lead", "tab_id": "w1:t9", "agent_status": "idle",
        }]}});
        let herdr = HERDR.replace(NO_AGENTS, &agents.to_string());
        fakes::executable(&self.root.path().join("bin/herdr"), herdr);
        let path = fakes::path_with([self.root.path().join("bin")]);
        let path = path.to_str().unwrap();
        let _broker = Broker::start_with_path(self.loopherd(), &self.config(), lead, "alpha", path);
        self.loopherd()
            .args(["feed", "alpha"])
            .env("HERDR_PANE_ID", "w1:p-lead")
            .output()
            .unwrap()
    }

    /// Keeps herd `alpha` as a joined machine's last sync with its authority left it.
    fn sync_alpha(&self) {
        let definition = fs::read_to_string(self.config().join("herds/alpha.toml")).unwrap();
        let state = json!({
            "herd": {"definition": definition, "prompts": {}}, "ledger": {}, "mailboxes": {},
            "marks": {}, "paused": null, "gates": [], "handoffs": {}, "panes": {},
        });
        let pin_prefix = "00".repeat(8);
        let cursors = self.state().join("authority/cursors").join(pin_prefix);
        fs::create_dir_all(&cursors).unwrap();
        let synced = json!({"cursor": 5, "state": state});
        fs::write(cursors.join("alpha"), synced.to_string()).unwrap();
    }

    /// Keeps `herds` as the names granted in the herds published to `url`.
    fn granted(&self, url: &str, herds: Value) {
        let authority = self.state().join("authority");
        fs::create_dir_all(&authority).unwrap();
        let kept = json!({"url": url, "herds": herds});
        fs::write(authority.join("grants.json"), kept.to_string()).unwrap();
    }

    fn members(&self) -> Vec<String> {
        let Ok(text) = fs::read(self.state().join("ledger.json")) else {
            return vec![];
        };
        let ledger: Value = serde_json::from_slice(&text).unwrap();
        ledger.as_object().unwrap().keys().cloned().collect()
    }
}

fn lines(out: &Output) -> Vec<String> {
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().map(str::to_string).collect()
}

#[test]
fn the_hosts_feed_starts_workers_while_its_serve_is_down_even_when_connections_are_dropped() {
    let desk = Machine::new(LISTENS);
    desk.pair("local.json", DROPS);

    let started = Instant::now();
    let out = desk.feed();

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        lines(&out),
        [
            DOWN,
            "added pr-1",
            "added pr-2",
            "alpha: 0 retired, 2 added, 0 skipped, 0 errors",
        ]
    );
    assert_eq!(desk.members(), ["pr-1", "pr-2"]);
    assert!(started.elapsed() < Duration::from_secs(60), "{started:?}");
}

#[test]
fn a_name_a_laptop_reserved_and_never_started_waits_for_release_while_serve_is_down() {
    let desk = Machine::new(LISTENS);
    desk.pair("local.json", DROPS);
    let log = desk.state().join("authority/log");
    fs::create_dir_all(&log).unwrap();
    let reservation = json!({"write_id": "w1", "body": {
        "kind": "reservation", "member": "pr-1", "card": "1", "host": "laptop",
        "at": "2026-12-01T10:00:00Z",
    }});
    fs::write(log.join("alpha.journal"), format!("{reservation}\n")).unwrap();

    let stuck = desk.feed();
    let release = desk.loopherd().args(["release", "pr-1"]).output().unwrap();
    let freed = desk.feed();

    assert_eq!(
        lines(&stuck)[1],
        "skipped pr-1: reserved by laptop since 2026-12-01T10:00:00Z with no member recorded; \
         if it isn't running there, the shepherd or the human clears it with \
         `loopherd release pr-1`"
    );
    assert_eq!(
        lines(&release),
        ["cleared laptop's reservation of pr-1 in alpha: feed may spawn it again"],
        "{release:?}"
    );
    assert!(
        lines(&freed).contains(&"added pr-1".to_string()),
        "{freed:?}"
    );
}

#[test]
fn a_feed_on_the_host_whose_config_toml_cant_be_read_starts_nobody() {
    let desk = Machine::new(&format!("{LISTENS}[max]\nalpha = 0\n"));

    let out = desk.feed();

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        err.contains("feed can't tell where to reserve names") && err.contains("config.toml"),
        "{err}"
    );
    assert!(desk.members().is_empty());
}

#[test]
fn a_leads_broker_on_the_host_feeds_while_serve_is_down() {
    let desk = Machine::new(LISTENS);
    desk.pair("local.json", DROPS);

    let out = desk.feed_as_lead("lead-alpha", Value::Null);

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let said = lines(&out);
    assert_eq!(said[..3], [DOWN, "added pr-1", "added pr-2"], "{out:?}");
    assert_eq!(desk.members(), ["lead-alpha", "pr-1", "pr-2"]);
}

#[test]
fn a_joined_machines_lead_feeds_nothing_while_the_authority_is_down() {
    let url = hangs_up();
    let laptop = Machine::new(&format!("authority = {url:?}\nhost = \"desk\"\n"));
    laptop.pair("client.json", &url);
    laptop.sync_alpha();

    let out = laptop.feed_as_lead("lead-alpha-desk", json!("desk"));

    refused_to_feed(&laptop, &out);
}

const NO_HOST: &str = "warning: names were checked on this machine, as no `loopherd host` runs \
                       here; start it to publish them";

/// A machine that joined the authority at `url` and shares herd `alpha` there,
/// whose `loopherd host` found no name granted in it.
fn sharing_alpha(url: &str) -> Machine {
    let desk = sharing_alpha_unread(url);
    desk.granted(url, json!({"alpha": {}}));
    desk
}

/// As [`sharing_alpha`], before any `loopherd host` that keeps its grants read its log.
fn sharing_alpha_unread(url: &str) -> Machine {
    let config = format!("authority = {url:?}\nhost = \"desk\"\n[shared]\nalpha = true\n");
    let desk = Machine::new(&config);
    desk.pair("client.json", url);
    desk
}

/// `loopherd host` on `machine`, once it said `line`.
fn hosting(machine: &Machine, line: &str) -> Served {
    let mut host = Served(
        machine
            .loopherd()
            .arg("host")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = std::io::BufReader::new(host.0.stderr.take().unwrap());
    let (said, saying) = std::sync::mpsc::channel();
    // Read to its end, so a full pipe never holds the host up.
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(stderr).map_while(Result::ok) {
            let _ = said.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if saying.recv_timeout(left).unwrap().contains(line) {
            return host;
        }
    }
}

fn fed_both(machine: &Machine, out: &Output, warning: &str) {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let said = lines(out);
    assert!(said[0].starts_with(warning), "{said:?}");
    let summary = "alpha: 0 retired, 2 added, 0 skipped, 0 errors";
    assert_eq!(said[1..], ["added pr-1", "added pr-2", summary], "{out:?}");
    let members = machine.members();
    let members: Vec<&String> = members.iter().filter(|m| m.starts_with("pr-")).collect();
    assert_eq!(members, ["pr-1", "pr-2"]);
}

#[test]
fn a_shared_herds_feed_starts_workers_here_with_no_loopherd_host_and_no_authority() {
    let desk = sharing_alpha(DROPS);
    let started = Instant::now();

    let out = desk.feed();

    fed_both(&desk, &out, NO_HOST);
    assert!(started.elapsed() < Duration::from_secs(60), "{started:?}");
}

#[test]
fn a_shared_herds_feed_starts_workers_here_while_loopherd_host_cant_reach_the_authority() {
    let url = hangs_up();
    let desk = sharing_alpha(&url);
    let _host = hosting(&desk, "sharing herds of this machine's");

    let out = desk.feed();

    let cant = format!(
        "warning: names were checked on this machine, as the authority couldn't be asked: \
         reach {url}: "
    );
    fed_both(&desk, &out, &cant);
}

#[test]
fn a_shared_herds_lead_feeds_through_its_broker_with_the_authority_down() {
    let desk = sharing_alpha(&hangs_up());

    let out = desk.feed_as_lead("lead-alpha", Value::Null);

    fed_both(&desk, &out, NO_HOST);
}

#[test]
fn a_shared_herds_feed_skips_a_name_loopherd_host_granted_another_machine() {
    let url = hangs_up();
    let desk = sharing_alpha(&url);
    let grant = json!({"card": "1", "host": "laptop", "at": "2026-12-01T10:00:00Z"});
    desk.granted(&url, json!({"alpha": {"pr-1": grant}}));

    let out = desk.feed();

    let said = lines(&out);
    assert!(
        said[1].starts_with("skipped pr-1: reserved by laptop since 2026-12-01T10:00:00Z"),
        "{said:?}"
    );
    assert_eq!(desk.members(), ["pr-2"]);
}

#[test]
fn a_private_herds_feed_warns_of_nothing_while_the_authority_is_down() {
    let desk = sharing_alpha(&hangs_up());
    let config = fs::read_to_string(desk.config().join("config.toml")).unwrap();
    let other = config.replace("alpha = true", "other = true");
    fs::write(desk.config().join("config.toml"), other).unwrap();

    let out = desk.feed();

    assert_eq!(lines(&out)[0], "added pr-1", "{out:?}");
}

#[test]
fn a_host_of_every_herd_here_feeds_too_while_the_remote_authority_is_down() {
    let url = hangs_up();
    let config = format!("host = \"desk\"\n[authority]\nurl = {url:?}\n");
    let desk = Machine::new(&config);
    desk.pair("client.json", &url);

    let unread = desk.feed();
    desk.granted(&url, json!({"alpha": {}}));
    let out = desk.feed();

    stopped_for_want_of_a_record(&unread);
    fed_both(&desk, &out, NO_HOST);
}

/// A machine on the old form, whose authority at `url` can't tell which herds it publishes.
fn on_the_old_form(url: &str) -> Machine {
    let desk = Machine::new(&format!("host = \"desk\"\n[authority]\nurl = {url:?}\n"));
    desk.pair("client.json", url);
    desk
}

#[test]
fn on_the_old_form_an_authority_that_cant_tell_whose_a_herd_is_leaves_feed_to_a_full_record() {
    let url = hangs_up();
    let desk = on_the_old_form(&url);
    let _host = hosting(&desk, "keeps [authority] url");

    let no_entry = desk.feed();
    let unsure = json!({"url": url, "herds": {"alpha": {}}, "unsure": ["alpha"]});
    fs::write(
        desk.state().join("authority/grants.json"),
        unsure.to_string(),
    )
    .unwrap();
    let unsure = desk.feed();
    desk.granted(&url, json!({"alpha": {}}));
    let config = desk.config().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, "not toml").unwrap();
    let unreadable = desk.feed();
    fs::write(&config, text).unwrap();
    assert!(desk.members().is_empty());
    let full = desk.feed();

    stopped_for_want_of_a_record(&no_entry);
    stopped_for_want_of_a_record(&unsure);
    assert_eq!(unreadable.status.code(), Some(1), "{unreadable:?}");
    let said = format!("{unreadable:?}");
    assert!(said.contains("config.toml"), "{said}");
    let warning = "warning: names were checked on this machine, as the authority couldn't be asked";
    fed_both(&desk, &full, warning);
}

#[test]
fn on_the_old_form_a_feed_beside_an_older_loopherd_host_starts_nobody() {
    let url = hangs_up();
    let desk = on_the_old_form(&url);
    desk.granted(&url, json!({"alpha": {}}));
    let _host = hosting(&desk, "keeps [authority] url");
    // One from before D510 wrote none on the old form.
    fs::remove_file(desk.state().join("authority/host.json")).unwrap();

    let out = desk.feed();

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(lines(&out)[0].contains("is an older one"), "{out:?}");
    assert!(desk.members().is_empty());
}

/// Whether `out` is a feed that stopped as nothing here says which names are granted.
fn stopped_for_want_of_a_record(out: &Output) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = lines(out);
    let why = "error: 1: reserve pr-1: names can't be checked on this machine, which has no full \
               record of those granted in alpha; start `loopherd host`";
    assert!(said[0].starts_with(why), "{said:?}");
    assert_eq!(said[1], "alpha: 0 retired, 0 added, 0 skipped, 1 error");
}

#[test]
fn a_shared_herds_feed_with_no_record_of_its_grants_starts_nobody() {
    let url = hangs_up();
    let desk = sharing_alpha_unread(&url);

    let without_host = desk.feed();
    let _host = hosting(&desk, "sharing herds of this machine's");
    let with_host = desk.feed();

    stopped_for_want_of_a_record(&without_host);
    stopped_for_want_of_a_record(&with_host);
    assert!(desk.members().is_empty());
}

#[test]
fn a_shared_herds_feed_beside_an_older_loopherd_host_starts_nobody() {
    let url = hangs_up();
    let desk = sharing_alpha(&url);
    let _host = hosting(&desk, "sharing herds of this machine's");
    let file = desk.state().join("authority/host.json");
    let mut told: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    told.as_object_mut().unwrap().remove("records_grants");
    fs::write(&file, told.to_string()).unwrap();

    let out = desk.feed();

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = lines(&out);
    assert!(said[0].contains("is an older one"), "{said:?}");
    assert!(desk.members().is_empty());
}

/// Whether `out` is a feed that stopped at its first reserve, starting nobody.
fn refused_to_feed(machine: &Machine, out: &Output) {
    refused_to_feed_saying(machine, out, "reach");
}

/// [`refused_to_feed`], for the reason that starts with `why` and the authority's URL.
fn refused_to_feed_saying(machine: &Machine, out: &Output, why: &str) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = lines(out);
    assert!(
        said[0].starts_with(&format!("error: 1: reserve pr-1: {why} https://"))
            && said[0].ends_with("check the authority is up; stopping"),
        "{said:?}"
    );
    assert_eq!(said[1], "alpha: 0 retired, 0 added, 0 skipped, 1 error");
    assert!(
        machine
            .members()
            .iter()
            .all(|name| !name.starts_with("pr-"))
    );
}

struct Served(Child);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve_check(machine: &Machine) -> Option<Value> {
    let out = machine
        .loopherd()
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let checks = json["checks"].as_array().or(json.as_array()).unwrap();
    checks
        .iter()
        .find(|check| check["name"] == "authority serve")
        .cloned()
}

#[test]
fn doctor_warns_while_a_listening_machines_serve_is_down_naming_the_command_that_starts_it() {
    let desk = Machine::new(LISTENS);

    let down = serve_check(&desk).unwrap();
    let mut serve = Served(
        desk.loopherd()
            .args(["authority", "serve", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut said = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(serve.0.stderr.as_mut().unwrap()),
        &mut said,
    )
    .unwrap();
    let up = serve_check(&desk).unwrap();

    assert_eq!(down["status"], "warning", "{down}");
    assert_eq!(down["fix"], "loopherd authority serve", "{down}");
    assert_eq!(up["status"], "ok", "{said}{up}");
    assert_eq!(serve_check(&Machine::new("host = \"desk\"\n")), None);
}
