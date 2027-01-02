use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;
use tungstenite::Message;
use tungstenite::protocol::frame::Frame;
use tungstenite::protocol::frame::coding::{Data, OpCode};

use super::client::{Address, Certificate, Follower, Pairing, Refusal, Socket, exchange, write_on};
use super::trust::{PeopleRefused, PersonView, Role, Trust, token_sha256};
use super::{Config, Identity, JournaledLog, RemoteLog, Running, join, start};
use crate::authority::{Authority, EmbeddedAuthority};
use crate::herd_log::{
    Appended, Batches, Event, Fold, Follow, Followed, HerdLog, InProcessLog, LogError, Snapshot,
    bodies, herd_log_conformance,
};
use crate::host_loop::requests::Writer;
use crate::keeper::{Keeper, Roster};
use crate::ledger::AgentRecord;
use crate::platform;
#[cfg(windows)]
use crate::replace::REPLACE_DENIED_WAIT;

mod turned_away;

const TOKEN: &str = "tok-laptop-0123456789";

herd_log_conformance!(served);

/// A journaled log in a dir kept as long as the log is.
struct Journaled {
    log: JournaledLog,
    _dir: TempDir,
}

impl HerdLog for Journaled {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        self.log.append(herd, write_id, body)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.log.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.log.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.log.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.log.compact(herd, through)
    }
}

fn journaled(fold: Fold) -> Box<dyn HerdLog> {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), fold).unwrap();
    Box::new(Journaled { log, _dir: dir })
}

/// A journaled log that restarts from its journals before every read, so each read sees only what replay folds back.
struct Restarting {
    log: std::sync::Mutex<Option<JournaledLog>>,
    fold: Fold,
    dir: TempDir,
}

impl Restarting {
    fn held(&self) -> std::sync::MutexGuard<'_, Option<JournaledLog>> {
        self.log.lock().unwrap()
    }

    fn restarted(&self) -> std::sync::MutexGuard<'_, Option<JournaledLog>> {
        let mut log = self.held();
        drop(log.take());
        *log = Some(JournaledLog::open(self.dir.path(), self.fold).unwrap());
        log
    }
}

impl HerdLog for Restarting {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        self.held().as_ref().unwrap().append(herd, write_id, body)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.restarted().as_ref().unwrap().read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.restarted().as_ref().unwrap().snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.restarted().as_ref().unwrap().herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.held().as_ref().unwrap().compact(herd, through)
    }
}

fn restarting(fold: Fold) -> Box<dyn HerdLog> {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), fold).unwrap();
    Box::new(Restarting {
        log: std::sync::Mutex::new(Some(log)),
        fold,
        dir,
    })
}

mod journaled_conformance {
    use crate::herd_log::herd_log_conformance;

    herd_log_conformance!(super::journaled);
}

mod journaled_across_restarts_conformance {
    use crate::herd_log::herd_log_conformance;

    herd_log_conformance!(super::restarting);
}

/// A log reached only through a pinned TLS socket; compaction goes to the served log, which the socket doesn't carry.
/// Appends reuse idle sockets: one each would exhaust Windows' ephemeral ports in the race.
struct Placement {
    remote: RemoteLog,
    idle: Mutex<BTreeMap<String, Vec<Socket>>>,
    served: Arc<dyn HerdLog>,
    _running: Running,
    _dir: TempDir,
}

impl Placement {
    fn idle_socket(&self, herd: &str) -> Option<Socket> {
        self.idle.lock().unwrap().get_mut(herd)?.pop()
    }

    fn keep(&self, herd: &str, socket: Socket) {
        let mut idle = self.idle.lock().unwrap();
        idle.entry(herd.to_string()).or_default().push(socket);
    }
}

impl HerdLog for Placement {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        let mut socket = match self.idle_socket(herd) {
            Some(socket) => socket,
            None => self.remote.open(herd, Some(write_id))?,
        };
        let appended = write_on(&mut socket, herd, write_id, body)?;
        self.keep(herd, socket);
        Ok(appended)
    }

    fn batches<'a>(&'a self, herd: &'a str) -> Box<dyn Batches + 'a> {
        self.remote.batches(herd)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.remote.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.remote.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.remote.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.served.compact(herd, through)
    }
}

fn served(fold: Fold) -> Box<dyn HerdLog> {
    let dir = TempDir::new().unwrap();
    let served: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(fold));
    let running = serve_with_token(dir.path(), served.clone(), TOKEN);
    let remote = client(&running, TOKEN);
    Box::new(Placement {
        remote,
        idle: Mutex::default(),
        served,
        _running: running,
        _dir: dir,
    })
}

fn serve_with_token(dir: &Path, log: Arc<dyn HerdLog>, token: &str) -> Running {
    serve_with_request_timeout(dir, log, token, super::REQUEST_TIMEOUT)
}

fn serve_with_request_timeout(
    dir: &Path,
    log: Arc<dyn HerdLog>,
    token: &str,
    request_timeout: Duration,
) -> Running {
    write_devices(dir, &[("laptop", token)]);
    start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: dir.join("authority"),
        log,
        request_timeout,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap()
}

fn write_devices(dir: &Path, devices: &[(&str, &str)]) {
    let entries: Vec<Value> = devices
        .iter()
        .map(|(name, token)| json!({"name": name, "token_sha256": token_sha256(token)}))
        .collect();
    let authority = dir.join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let text = json!({ "devices": entries }).to_string();
    std::fs::write(authority.join("devices.json"), text).unwrap();
}

fn served_log(dir: &Path) -> (Arc<dyn HerdLog>, Running) {
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(bodies));
    let running = serve_with_token(dir, log.clone(), TOKEN);
    (log, running)
}

/// Follows `log`'s herds as their host, as `loopherd host` does.
fn follows_as_host(log: &RemoteLog) -> Arc<crate::joined::Follows> {
    let log = log.clone();
    Arc::new(move |herd: &str, cursor: u64| {
        Box::new(log.follow_as_host(herd, cursor)) as Box<dyn Follow>
    })
}

fn client(running: &Running, token: &str) -> RemoteLog {
    let pin = Certificate::Pinned(running.fingerprint());
    RemoteLog::new(running.addrs()[0].into(), pin, token).unwrap()
}

#[test]
fn a_herd_near_every_limit_at_once_opens_snapshots_and_compacts() {
    let dir = TempDir::new().unwrap();
    let journals = dir.path().join("journals");
    let open = || JournaledLog::open(&journals, crate::herd_state::fold).unwrap();
    let log = open();
    let write = |id: String, body: Value| match log.append("alpha", &id, body).unwrap() {
        Appended::New(seq) => seq,
        duplicate => panic!("{id}: {duplicate:?}"),
    };
    // The mailboxes at their own limit, 16 of 256 KiB.
    for (member, n) in (0..17).flat_map(|m| (0..5).map(move |n| (m, n))) {
        let entry =
            json!({"at": "2026-12-29T09:00:00Z", "kind": "note", "text": "m".repeat(52_000)});
        let body = json!({"kind": "mailbox.appended", "member": format!("lh-{member}"), "index": n, "entry": entry});
        write(format!("authority:sync-{member}-{n}"), body);
    }
    // The herd file, a ledger of retired members, and two full gate files.
    let definition = json!({"kind": "herd.defined", "definition": "", "prompts": {"lead.md": "p".repeat(60_000)}});
    write("authority:adopt-1".into(), definition);
    for n in 0..40 {
        let record = json!({"retired": true, "prompt": "r".repeat(60_000)});
        let body =
            json!({"kind": "ledger.member_set", "member": format!("old-{n}"), "record": record});
        write(format!("authority:sync-ledger-{n}"), body);
    }
    for n in 0..40 {
        let body =
            json!({"kind": "gates.recorded", "index": n, "run": {"head": "g".repeat(52_000)}});
        write(format!("authority:sync-gates-{n}"), body);
    }
    let text = "x".repeat(4000);
    for n in 0..1001 {
        let sent = json!({"kind": "shepherd.message", "from": "olive", "at": "2026-12-29T10:00:00Z", "about": null, "text": text});
        let message = write(format!("authority:shepherd-message-{n}"), sent);
        let claimed = json!({"kind": "shepherd.claimed", "message": message, "host": "desk", "at": "2026-12-29T10:01:00Z"});
        write(format!("authority:shepherd-claimed-{n}"), claimed);
        let replied = json!({"kind": "shepherd.replied", "message": message, "from": "shepherd", "host": "desk", "at": "2026-12-29T10:02:00Z", "text": text});
        write(format!("authority:shepherd-replied-{n}"), replied);
    }
    let folded = log.snapshot("alpha").unwrap();
    assert_eq!(crate::shepherd_mail::messages(&folded.state).len(), 1000);
    assert_eq!(crate::shepherd_mail::replies(&folded.state).len(), 1000);
    let sent = folded.state.to_string().len();
    // Over the 16 MiB that a client took of one frame before D516.
    assert!((16 << 20..18 << 20).contains(&sent), "{sent}");
    log.compact("alpha", folded.cursor).unwrap();
    drop(log);

    let log: Arc<dyn HerdLog> = Arc::new(open());
    let running = serve_with_token(dir.path(), log, TOKEN);
    let read = client(&running, TOKEN).snapshot("alpha").unwrap();

    assert!(read == folded, "the snapshot changed on its way");
}

#[test]
fn a_token_no_device_holds_is_unauthorized() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let refused = client(&running, "not-a-paired-token").herds();
    assert!(
        matches!(&refused, Err(LogError::Transport(m)) if m.starts_with("unauthorized")),
        "{refused:?}"
    );
}

#[test]
fn a_revoked_device_is_refused_on_its_next_request() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    assert!(client(&running, TOKEN).herds().is_ok());
    write_devices(dir.path(), &[]);
    let refused = client(&running, TOKEN).herds();
    assert!(
        matches!(&refused, Err(LogError::Transport(m)) if m.starts_with("unauthorized")),
        "{refused:?}"
    );
}

#[test]
fn herds_lists_the_herds_that_have_a_log() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let remote = client(&running, TOKEN);
    assert_eq!(remote.herds().unwrap(), Vec::<String>::new());
    remote.append("beta", "b1", json!(1)).unwrap();
    remote.append("alpha", "a1", json!(2)).unwrap();
    assert_eq!(remote.herds().unwrap(), ["alpha", "beta"]);
}

#[test]
fn people_lists_everyone_to_any_paired_device_and_says_which_of_them_asked() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let phone = paired(&running, dir.path(), Some("alice"), "tablet");
    paired(&running, dir.path(), Some("bob"), "bobs");
    let trust = trust(dir.path());
    trust
        .set_person("alice", None, Some("alice-gh"))
        .unwrap()
        .unwrap();
    trust.remove_person("bob", &[]).unwrap().unwrap();
    let ids: Vec<(String, String, Option<String>)> = (trust.people().unwrap().into_iter())
        .map(|view| (view.person.id, view.person.name, view.person.removed_at))
        .collect();
    let [(owner, name, _), (alice, _, _), (bob, _, removed_at)] = &ids[..] else {
        panic!("{ids:?}");
    };
    let people = json!([
        {"id": owner, "name": name, "role": "owner"},
        {"id": alice, "name": "alice", "role": "operator", "github": "alice-gh"},
        {"id": bob, "name": "bob", "role": "operator", "removed_at": removed_at.as_ref().unwrap()},
    ]);

    assert_eq!(
        client(&running, TOKEN).people().unwrap(),
        Some(json!({"people": people, "you": owner}))
    );
    assert_eq!(
        client(&running, &phone).people().unwrap(),
        Some(json!({"people": people, "you": alice}))
    );
    let refused = client(&running, "not-a-paired-token").people();
    assert!(
        matches!(&refused, Err(LogError::Transport(m)) if m.starts_with("unauthorized")),
        "{refused:?}"
    );
}

#[test]
fn an_authority_from_before_the_people_list_gives_none() {
    let dir = TempDir::new().unwrap();
    let body = json!({"code": "not_found", "message": "no such path"});
    let old = refusing_upgrades(dir.path(), "404 Not Found", body);
    assert_eq!(old.people().unwrap(), None);
}

#[test]
fn a_write_under_the_authority_prefix_is_refused_and_appends_nothing() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let refused = client(&running, TOKEN).append("alpha", "authority:adopt-1", json!(1));
    assert_eq!(
        refused,
        Err(LogError::BadWriteId("authority:adopt-1".into()))
    );
    assert_eq!(log.herds().unwrap(), Vec::<String>::new());
}

#[test]
fn a_restart_replays_the_journal_to_the_same_log() {
    let dir = TempDir::new().unwrap();
    let journal = dir.path().join("log");
    {
        let log = JournaledLog::open(&journal, bodies).unwrap();
        log.append("alpha", "a1", json!(1)).unwrap();
        log.append("alpha", "a2", json!(2)).unwrap();
        log.append("alpha", "a3", json!(3)).unwrap();
        log.compact("alpha", 1).unwrap();
    }
    let log = JournaledLog::open(&journal, bodies).unwrap();
    assert_eq!(log.snapshot("alpha").unwrap().cursor, 3);
    assert_eq!(log.snapshot("alpha").unwrap().state, json!([1, 2, 3]));
    assert_eq!(
        log.read_after("alpha", 0),
        Err(LogError::CursorCompacted {
            cursor: 0,
            compacted: 1
        })
    );
    assert_eq!(
        log.append("alpha", "a2", json!(2)),
        Ok(Appended::Duplicate(2))
    );
    assert_eq!(log.append("alpha", "a4", json!(4)), Ok(Appended::New(4)));
}

#[test]
fn the_certificate_and_key_are_kept_and_owner_only() {
    let dir = TempDir::new().unwrap();
    let first = Identity::load_or_create(dir.path()).unwrap();
    let second = Identity::load_or_create(dir.path()).unwrap();
    assert_eq!(first.fingerprint, second.fingerprint);
    assert_eq!(
        platform::mode_of(&dir.path().join("key.pem")).unwrap() & 0o777,
        0o600
    );
}

#[test]
fn a_herd_name_no_file_can_hold_is_refused_and_the_journal_keeps_writing() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    let nul = "bad\0name";
    assert_eq!(
        log.append(nul, "w1", json!(1)),
        Err(LogError::BadHerdName(nul.into()))
    );
    assert_eq!(log.herds().unwrap(), Vec::<String>::new());
    assert_eq!(log.append("alpha", "a1", json!(2)), Ok(Appended::New(1)));
}

fn case_twin(herd: &str, held: &str) -> Result<Appended, LogError> {
    Err(LogError::CaseTwin {
        herd: herd.into(),
        held: held.into(),
    })
}

#[test]
fn a_herd_named_like_a_held_one_in_another_case_is_refused_even_after_a_restart() {
    for (first, second) in [("web", "Web"), ("Web", "web")] {
        let dir = TempDir::new().unwrap();
        let log = JournaledLog::open(dir.path(), bodies).unwrap();
        assert_eq!(log.append(first, "w1", json!(1)), Ok(Appended::New(1)));
        assert_eq!(log.append(second, "w1", json!(2)), case_twin(second, first));
        assert_eq!(log.herds().unwrap(), vec![first.to_string()]);
        drop(log);
        let log = JournaledLog::open(dir.path(), bodies).unwrap();
        assert_eq!(
            log.compact(second, 0),
            Err(LogError::CaseTwin {
                herd: second.into(),
                held: first.into()
            })
        );
        assert_eq!(log.append(first, "w2", json!(3)), Ok(Appended::New(2)));
    }
}

#[test]
fn a_remote_client_hears_a_case_twin_refusal_as_one() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> =
        Arc::new(JournaledLog::open(&dir.path().join("log"), bodies).unwrap());
    let running = serve_with_token(dir.path(), log, TOKEN);
    let remote = client(&running, TOKEN);
    assert_eq!(remote.append("web", "w1", json!(1)), Ok(Appended::New(1)));
    assert_eq!(
        remote.append("Web", "w1", json!(2)),
        case_twin("Web", "web")
    );
}

#[test]
fn the_case_twin_refusal_says_so() {
    let refusal = LogError::CaseTwin {
        herd: "Web".into(),
        held: "web".into(),
    };
    assert_eq!(refusal.code(), "bad_herd_name");
    assert_eq!(
        refusal.to_string(),
        r#""Web" differs only in case from the herd "web", which this authority holds"#
    );
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn journal_files(dir: &Path) -> Vec<String> {
    let mut names = file_names(dir);
    names.retain(|name| {
        let extension = Path::new(name).extension();
        extension.is_some_and(|ext| ext == "journal" || ext == "jsonl")
    });
    names
}

#[test]
fn herds_one_filesystem_could_fold_together_keep_files_of_their_own_across_a_restart() {
    let dir = TempDir::new().unwrap();
    let herds = [
        "caf\u{e9}",
        "cafe\u{301}",
        "stra\u{df}e",
        "strasse",
        "\u{17f}t",
        "st",
        "\u{131}d",
        "id",
    ];
    {
        let log = JournaledLog::open(dir.path(), bodies).unwrap();
        for (n, herd) in herds.iter().enumerate() {
            assert_eq!(
                log.append(herd, "w1", json!(n)),
                Ok(Appended::New(1)),
                "{herd}"
            );
        }
    }
    let files = journal_files(dir.path());
    assert_eq!(files.len(), herds.len(), "{files:?}");
    assert!(files.iter().all(|name| name.is_ascii()), "{files:?}");
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    for (n, herd) in herds.iter().enumerate() {
        assert_eq!(log.snapshot(herd).unwrap().state, json!([n]), "{herd}");
    }
}

#[test]
fn a_herd_named_as_a_windows_device_journals_under_a_name_windows_takes() {
    let dir = TempDir::new().unwrap();
    let herds = [
        "con",
        "nul.txt",
        "aux",
        "prn",
        "com1",
        "lpt9.log",
        "trailing.",
    ];
    {
        let log = JournaledLog::open(dir.path(), bodies).unwrap();
        for herd in herds {
            assert_eq!(log.append(herd, "w1", json!(herd)), Ok(Appended::New(1)));
        }
    }
    let devices = ["con", "prn", "aux", "nul", "com1", "lpt9"];
    for name in journal_files(dir.path()) {
        let base = name.split('.').next().unwrap().to_lowercase();
        assert!(!devices.contains(&base.as_str()), "{name}");
        let stem = Path::new(&name).file_stem().unwrap().to_str().unwrap();
        assert!(!stem.ends_with('.'), "{name}");
    }
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    let mut held = log.herds().unwrap();
    held.sort();
    let mut expected: Vec<String> = herds.iter().map(|herd| herd.to_string()).collect();
    expected.sort();
    assert_eq!(held, expected);
}

#[test]
fn backslash_and_colon_names_are_refused_on_every_platform() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    for herd in ["a\\b", "c:d", "e*f"] {
        assert_eq!(
            log.append(herd, "w1", json!(1)),
            Err(LogError::BadHerdName(herd.into()))
        );
    }
    assert_eq!(log.herds().unwrap(), Vec::<String>::new());
}

fn line(write_id: &str, body: Value) -> String {
    format!("{}\n", json!({"write_id": write_id, "body": body}))
}

#[test]
fn twins_journaled_on_a_case_sensitive_filesystem_both_keep_writing_to_their_own_files() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("Web.jsonl"), line("u1", json!("upper"))).unwrap();
    std::fs::write(dir.path().join("web.jsonl"), line("l1", json!("lower"))).unwrap();
    // A filesystem that folds case wrote one file, so the twins never existed.
    if journal_files(dir.path()).len() != 2 {
        return;
    }
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(
        log.append("Web", "u2", json!("upper")),
        Ok(Appended::New(2))
    );
    assert_eq!(
        log.append("web", "l2", json!("lower")),
        Ok(Appended::New(2))
    );
    assert!(matches!(
        log.append("WEB", "w1", json!(1)),
        Err(LogError::CaseTwin { .. })
    ));
    assert_eq!(journal_files(dir.path()), ["Web.jsonl", "web.jsonl"]);
    let upper = std::fs::read_to_string(dir.path().join("Web.jsonl")).unwrap();
    assert_eq!(
        upper,
        line("u1", json!("upper")) + &line("u2", json!("upper"))
    );
}

#[test]
fn two_files_journaling_one_herd_refuse_start_naming_both() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("Web.jsonl"), line("a", json!(1))).unwrap();
    std::fs::write(dir.path().join("%57eb.journal"), line("b", json!(2))).unwrap();
    let refused = JournaledLog::open(dir.path(), bodies)
        .err()
        .unwrap()
        .to_string();
    assert!(
        refused.contains("Web.jsonl") && refused.contains("%57eb.journal"),
        "{refused}"
    );
}

#[test]
fn a_journal_from_before_escaping_names_its_herd_literally_and_keeps_taking_its_writes() {
    let dir = TempDir::new().unwrap();
    let long = "\u{732b}".repeat(23);
    for herd in ["a%41", "loopherd-core", long.as_str()] {
        let path = dir.path().join(format!("{herd}.{}", "jsonl"));
        std::fs::write(path, line("w1", json!(herd))).unwrap();
    }
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    for herd in ["a%41", "loopherd-core", long.as_str()] {
        assert_eq!(
            log.append(herd, "w2", json!(herd)),
            Ok(Appended::New(2)),
            "{herd}"
        );
    }
    assert_eq!(log.append("aA", "w1", json!(1)), Ok(Appended::New(1)));
    assert_eq!(journal_files(dir.path()).len(), 4);
}

#[cfg(target_os = "macos")]
#[test]
fn a_journal_from_before_escaping_listed_in_nfd_takes_its_herds_nfc_writes() {
    let dir = TempDir::new().unwrap();
    let listed = format!("cafe\u{301}.{}", "jsonl");
    std::fs::write(dir.path().join(&listed), line("w1", json!(1))).unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(
        log.append("caf\u{e9}", "w2", json!(2)),
        Ok(Appended::New(2))
    );
    assert_eq!(journal_files(dir.path()), [listed]);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_journal_from_before_escaping_named_in_nfd_keeps_its_herd_apart_from_the_nfc_one() {
    let dir = TempDir::new().unwrap();
    let nfd = format!("cafe\u{301}.{}", "jsonl");
    let nfc = format!("caf\u{e9}.{}", "jsonl");
    std::fs::write(dir.path().join(&nfd), line("w1", json!("nfd"))).unwrap();
    std::fs::write(dir.path().join(&nfc), line("w1", json!("nfc"))).unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(
        log.append("cafe\u{301}", "w2", json!(2)),
        Ok(Appended::New(2))
    );
    assert_eq!(
        log.append("caf\u{e9}", "w2", json!(2)),
        Ok(Appended::New(2))
    );
    assert_eq!(journal_files(dir.path()), [nfd, nfc]);
}

#[test]
fn a_new_herd_whose_journal_name_would_be_too_long_is_refused() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    let long = "\u{732b}".repeat(27);
    assert_eq!(
        log.append(&long, "w1", json!(1)),
        Err(LogError::BadHerdName(long.clone()))
    );
    assert_eq!(journal_files(dir.path()), Vec::<String>::new());
}

#[test]
fn an_escaped_journal_name_this_authority_never_writes_refuses_start() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("web%zz.journal"), line("a", json!(1))).unwrap();
    let refused = JournaledLog::open(dir.path(), bodies)
        .err()
        .unwrap()
        .to_string();
    assert!(refused.contains("web%zz.journal"), "{refused}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_journal_whose_name_is_not_utf8_refuses_start_naming_it() {
    use std::os::unix::ffi::OsStrExt;
    for name in [&b"\xff.jsonl"[..], &b"web\xfe.journal"[..]] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(std::ffi::OsStr::from_bytes(name));
        std::fs::write(&path, line("a", json!(1))).unwrap();
        let refused = JournaledLog::open(dir.path(), bodies)
            .err()
            .unwrap()
            .to_string();
        assert!(refused.contains("not a UTF-8 name"), "{refused}");
        assert!(refused.contains(&path.display().to_string()), "{refused}");
    }
}

#[test]
fn an_empty_journal_left_by_a_crash_is_removed_and_blocks_no_twin() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("%46ull.journal"), "").unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(log.herds().unwrap(), Vec::<String>::new());
    assert_eq!(log.append("full", "w1", json!(1)), Ok(Appended::New(1)));
    assert_eq!(journal_files(dir.path()), ["full.journal"]);
}

#[test]
fn two_spellings_of_one_dir_are_one_authority() {
    let dir = TempDir::new().unwrap();
    let journal = dir.path().join("log");
    let _first = JournaledLog::open(&journal, bodies).unwrap();
    let refused = JournaledLog::open(&journal.join("."), bodies)
        .err()
        .unwrap()
        .to_string();
    assert!(refused.contains("another authority"), "{refused}");
}

#[test]
fn a_journal_that_cannot_open_fails_only_its_write_and_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(log.append("alpha", "a1", json!(1)), Ok(Appended::New(1)));
    std::fs::create_dir(dir.path().join("beta.journal")).unwrap();
    assert!(matches!(
        log.append("beta", "b1", json!(1)),
        Err(LogError::Internal(_))
    ));
    assert_eq!(log.herds().unwrap(), vec!["alpha".to_string()]);
    assert_eq!(log.append("alpha", "a2", json!(2)), Ok(Appended::New(2)));
    std::fs::remove_dir(dir.path().join("beta.journal")).unwrap();
    assert_eq!(log.append("beta", "b1", json!(1)), Ok(Appended::New(1)));
}

#[test]
fn a_first_write_memory_refuses_leaves_no_journal_behind() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert!(matches!(
        log.append("Web", "", json!(1)),
        Err(LogError::BadWriteId(_))
    ));
    assert_eq!(journal_files(dir.path()), Vec::<String>::new());
    assert_eq!(log.append("web", "w1", json!(1)), Ok(Appended::New(1)));
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_journal_write_refuses_every_herd_until_restart() {
    let dir = TempDir::new().unwrap();
    let full = dir.path().join(format!("full.{}", "jsonl"));
    std::fs::write(&full, line("f0", json!(0))).unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(log.append("alpha", "a1", json!(1)), Ok(Appended::New(1)));
    std::fs::remove_file(&full).unwrap();
    std::os::unix::fs::symlink("/dev/full", &full).unwrap();
    assert!(matches!(
        log.append("full", "f1", json!(1)),
        Err(LogError::Internal(_))
    ));
    let broken = LogError::Internal("a journal write failed; restart the authority".into());
    assert_eq!(log.append("alpha", "a2", json!(2)), Err(broken.clone()));
    assert_eq!(log.herds(), Err(broken));
}

#[test]
fn a_whole_last_line_that_is_no_journal_line_refuses_start_with_or_without_its_newline() {
    for ending in ["", "\n"] {
        let dir = TempDir::new().unwrap();
        let text = line("a1", json!(1)) + r#"{"neither": 1}"# + ending;
        std::fs::write(dir.path().join("alpha.jsonl"), &text).unwrap();
        let refused = JournaledLog::open(dir.path(), bodies)
            .err()
            .unwrap()
            .to_string();
        assert!(refused.contains("alpha.jsonl:2"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("alpha.jsonl")).unwrap(),
            text
        );
    }
}

#[test]
fn a_second_authority_on_the_same_dir_is_refused() {
    let dir = TempDir::new().unwrap();
    let _first = JournaledLog::open(dir.path(), bodies).unwrap();
    let second = JournaledLog::open(dir.path(), bodies);
    assert!(second.is_err());
}

const LOCK_CHILD: &str = "serve::tests::lock_child";

/// Not a check: the other process the lock tests spawn, which opens `LOOPHERD_TEST_LOCK_DIR`'s journal and says how it went.
#[test]
#[ignore = "run by the lock tests as their second process"]
fn lock_child() {
    let Some(dir) = std::env::var_os("LOOPHERD_TEST_LOCK_DIR") else {
        return;
    };
    match JournaledLog::open(Path::new(&dir), bodies) {
        Ok(_log) => {
            println!("LOCK taken");
            let _ = std::io::stdin().read_to_end(&mut Vec::new());
        }
        Err(e) => println!("LOCK refused: {e:#}"),
    }
}

fn spawn_lock_child(dir: &Path) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args([LOCK_CHILD, "--exact", "--ignored", "--nocapture"])
        .env("LOOPHERD_TEST_LOCK_DIR", dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

/// The child's `LOCK …` line, read as soon as it is printed.
fn lock_line(child: &mut std::process::Child) -> String {
    use std::io::BufRead;
    let stdout = std::io::BufReader::new(child.stdout.as_mut().unwrap());
    stdout
        .lines()
        .map(Result::unwrap)
        .find(|line| line.starts_with("LOCK "))
        .unwrap_or_default()
}

#[test]
fn a_journal_another_process_serves_is_refused_until_it_exits() {
    let dir = TempDir::new().unwrap();
    let mut child = spawn_lock_child(dir.path());
    assert_eq!(lock_line(&mut child), "LOCK taken");
    let refused = JournaledLog::open(dir.path(), bodies)
        .err()
        .unwrap()
        .to_string();
    assert!(refused.contains("another authority"), "{refused}");
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert!(JournaledLog::open(dir.path(), bodies).is_ok());
}

#[test]
fn a_journal_this_process_serves_is_refused_to_another_process() {
    let dir = TempDir::new().unwrap();
    let _log = JournaledLog::open(dir.path(), bodies).unwrap();
    let mut child = spawn_lock_child(dir.path());
    let said = lock_line(&mut child);
    child.wait().unwrap();
    assert!(
        said.starts_with("LOCK refused: another authority"),
        "{said}"
    );
}

#[cfg(unix)]
#[test]
fn a_dropped_authority_frees_its_dir_while_a_child_it_spawned_still_runs() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    let inherited = log.lock_file().try_clone().unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .stdin(inherited)
        .spawn()
        .unwrap();
    drop(log);
    let reopened = JournaledLog::open(dir.path(), bodies);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(reopened.is_ok(), "{:#}", reopened.err().unwrap());
}

#[test]
fn a_last_line_cut_short_by_a_crash_is_dropped_on_restart() {
    let dir = TempDir::new().unwrap();
    {
        let log = JournaledLog::open(dir.path(), bodies).unwrap();
        log.append("alpha", "a1", json!(1)).unwrap();
        log.append("alpha", "a2", json!(2)).unwrap();
    }
    let journal = dir.path().join("alpha.journal");
    let mut text = std::fs::read_to_string(&journal).unwrap();
    text.push_str(r#"{"write_id":"a3","bo"#);
    std::fs::write(&journal, text).unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(log.snapshot("alpha").unwrap().cursor, 2);
    assert_eq!(log.append("alpha", "a3", json!(3)), Ok(Appended::New(3)));
}

fn trust(dir: &Path) -> Trust {
    Trust::at(dir.join("authority"))
}

fn pair(running: &Running, code: &str, device: &str) -> Result<String, Refusal> {
    let pairing = Pairing::connect(running.addrs()[0].into(), Some(running.fingerprint()))
        .map_err(Refusal::transport)?;
    let pin = Certificate::Pinned(running.fingerprint());
    assert_eq!(pairing.certificate(), pin);
    pairing.pair(code, device)
}

#[test]
fn a_pairing_code_trades_for_a_token_that_reads_the_log_and_only_its_hash_is_kept() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let token = pair(&running, &code.to_lowercase(), "phone").unwrap();
    assert!(client(&running, &token).herds().is_ok());
    let devices = std::fs::read_to_string(dir.path().join("authority/devices.json")).unwrap();
    assert!(devices.contains(&token_sha256(&token)), "{devices}");
    assert!(!devices.contains(&token), "{devices}");
}

#[cfg(windows)]
#[test]
fn a_pairing_waits_out_a_brief_reader_of_the_devices_file() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let issued = trust(dir.path()).issue(SystemTime::now(), None).unwrap();
    let reader = std::fs::File::open(dir.path().join("authority/devices.json")).unwrap();

    let (token, paired_at, let_go_at) = std::thread::scope(|s| {
        let holder = s.spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            let let_go_at = Instant::now();
            drop(reader);
            let_go_at
        });
        let token = pair(&running, &issued.code, "phone").unwrap();
        // Read before the join, which waits for the holder whatever pairing did.
        let paired_at = Instant::now();
        (token, paired_at, holder.join().unwrap())
    });

    assert!(
        paired_at >= let_go_at,
        "paired {:?} before the reader let go",
        let_go_at - paired_at
    );
    assert!(client(&running, &token).herds().is_ok());
}

#[cfg(windows)]
#[test]
fn a_pairing_refused_by_a_lasting_reader_names_the_devices_file_and_keeps_the_code() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let issued = trust(dir.path()).issue(SystemTime::now(), None).unwrap();
    let before = devices_json(dir.path());
    let reader = std::fs::File::open(dir.path().join("authority/devices.json")).unwrap();

    let started = Instant::now();
    let refused = pair(&running, &issued.code, "phone").unwrap_err();
    let took = started.elapsed();

    let margin = Duration::from_millis(500);
    assert!(took >= REPLACE_DENIED_WAIT - margin, "{took:?}");
    assert_eq!(refused.code, "internal");
    assert!(refused.message.contains("devices.json"), "{refused}");
    assert!(refused.message.contains("os error 5"), "{refused}");
    assert_eq!(devices_json(dir.path()), before);
    drop(reader);
    assert!(pair(&running, &issued.code, "phone").is_ok());
}

#[test]
fn a_reader_of_the_devices_file_sees_it_whole_while_devices_pair() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let pairing_done = AtomicBool::new(false);

    std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let mut reads = 0;
            while !pairing_done.load(Ordering::Relaxed) {
                assert!(devices_json(dir.path())["devices"].is_array());
                reads += 1;
            }
            reads
        });
        let pairings = s.spawn(|| {
            for n in 0..10 {
                paired(&running, dir.path(), None, &format!("phone-{n}"));
            }
        });
        let paired = pairings.join();
        pairing_done.store(true, Ordering::Relaxed);
        paired.unwrap();
        assert!(reader.join().unwrap() > 0);
    });
}

fn refused_with(outcome: Result<String, Refusal>) -> String {
    match outcome {
        Ok(_) => panic!("paired"),
        Err(refusal) => refusal.code,
    }
}

#[test]
fn a_wrong_code_is_refused_and_leaves_the_right_one_good() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let wrong = match code.starts_with('0') {
        true => format!("1{}", &code[1..]),
        false => format!("0{}", &code[1..]),
    };
    assert_eq!(
        refused_with(pair(&running, &wrong, "phone")),
        "bad_pairing_code"
    );
    assert_eq!(
        refused_with(pair(&running, "not a code", "phone")),
        "bad_pairing_code"
    );
    assert!(pair(&running, &code, "phone").is_ok());
}

#[test]
fn a_used_code_is_refused() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    pair(&running, &code, "phone").unwrap();
    assert_eq!(
        refused_with(pair(&running, &code, "tablet")),
        "bad_pairing_code"
    );
}

#[test]
fn an_expired_code_is_refused() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let ten_minutes_ago = SystemTime::now() - Duration::from_secs(10 * 60);
    let code = trust(dir.path()).issue(ten_minutes_ago, None).unwrap().code;
    assert_eq!(
        refused_with(pair(&running, &code, "phone")),
        "bad_pairing_code"
    );
}

#[test]
fn a_device_name_in_use_is_refused_and_the_code_stays_good_for_another() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    assert_eq!(
        refused_with(pair(&running, &code, "laptop")),
        "device_exists"
    );
    assert!(pair(&running, &code, "laptop-2").is_ok());
}

#[test]
fn a_revoked_devices_name_pairs_again_only_for_its_own_person_so_no_one_inherits_its_members() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    assert!(trust(dir.path()).revoke("laptop").unwrap());
    let bobs = trust(dir.path())
        .issue(SystemTime::now(), Some("bob"))
        .unwrap()
        .code;

    assert_eq!(
        refused_with(pair(&running, &bobs, "laptop")),
        "device_name_taken"
    );
    assert!(pair(&running, &bobs, "bobs-laptop").is_ok());
    let owners = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    assert!(pair(&running, &owners, "laptop").is_ok());
}

#[test]
fn a_second_owners_revoked_name_is_refused_to_a_code_for_no_one_named_saying_whose_it_is() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let trust = trust(dir.path());
    let code_for = |person| trust.issue(SystemTime::now(), person).unwrap().code;
    assert!(pair(&running, &code_for(Some("olive")), "olives-laptop").is_ok());
    trust
        .set_person("olive", Some(Role::Owner), None)
        .unwrap()
        .unwrap();
    assert!(trust.revoke("olives-laptop").unwrap());

    let refused = pair(&running, &code_for(None), "olives-laptop").unwrap_err();

    assert_eq!(refused.code, "device_name_taken");
    assert_eq!(
        refused.message,
        "olives-laptop was olive's device; pick another name, or if it is still olive's, \
         pair it with a code from `loopherd authority pair --person olive`"
    );
    assert!(pair(&running, &code_for(Some("olive")), "olives-laptop").is_ok());
}

#[test]
fn a_device_name_outside_the_rules_is_refused() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    assert_eq!(refused_with(pair(&running, &code, "")), "bad_device_name");
    assert_eq!(
        refused_with(pair(&running, &code, "my laptop")),
        "bad_device_name"
    );
    assert!(pair(&running, &code, "my-laptop").is_ok());
}

#[test]
fn revoking_a_device_closes_its_open_socket_with_4401_at_once() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "a1", json!(1)).unwrap();
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    let follow = json!({"type": "follow", "cursor": 0}).to_string();
    socket.send(tungstenite::Message::text(follow)).unwrap();
    while !socket.read().unwrap().to_string().contains("caught_up") {}
    let tcp = &socket.get_ref().sock;
    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    assert!(trust(dir.path()).revoke("laptop").unwrap());
    let revoked = Instant::now();
    let close = loop {
        match socket.read().unwrap() {
            tungstenite::Message::Close(frame) => break frame,
            _ => continue,
        }
    };
    assert_eq!(close.map(|frame| u16::from(frame.code)), Some(4401));
    assert!(revoked.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_revoked_devices_socket_takes_late_writes_until_the_close_is_answered() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    assert!(trust(dir.path()).revoke("laptop").unwrap());
    while !matches!(socket.read().unwrap(), tungstenite::Message::Close(_)) {}
    let closed = Instant::now();

    let write = json!({"type": "write", "write_id": "w1", "body": {"kind": "note"}});
    let mut late = Vec::new();
    let mut frame = Frame::message(write.to_string(), OpCode::Data(Data::Text), true);
    frame.header_mut().mask = Some([1, 2, 3, 4]);
    frame.format(&mut late).unwrap();
    let stream = socket.get_mut();
    stream.write_all(&late).unwrap();
    stream.flush().unwrap();
    let wait = Some(Duration::from_millis(100));
    stream.sock.set_read_timeout(wait).unwrap();
    let still_open = stream.sock.peek(&mut [0]).unwrap_err();
    assert!(
        matches!(
            still_open.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut
        ),
        "{still_open}"
    );

    stream
        .sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert!(socket.read().is_err());
    assert!(closed.elapsed() < super::socket::CLOSE_WAIT);
    assert!(log.read_after("alpha", 0).is_err());
}

#[test]
fn a_request_with_no_token_is_unauthorized() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let mut stream = client(&running, TOKEN).tls_stream().unwrap();
    let request = "GET /v1/herds HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let (status, reply) = exchange(&mut stream, request).unwrap();
    assert_eq!(
        (status, reply["code"].as_str()),
        (401, Some("unauthorized"))
    );
}

const UPGRADE: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

/// `request` (a method and path) with `headers`, and the status and JSON body it is refused with.
fn refusal(running: &Running, request: &str, headers: &str) -> (u16, String) {
    let mut stream = client(running, TOKEN).tls_stream().unwrap();
    let request =
        format!("{request} HTTP/1.1\r\nHost: localhost\r\n{headers}Connection: close\r\n\r\n");
    let (status, reply) = exchange(&mut stream, &request).unwrap();
    (
        status,
        reply["code"].as_str().unwrap_or_default().to_string(),
    )
}

fn bearer(token: &str) -> String {
    format!("Authorization: Bearer {token}\r\n")
}

#[test]
fn a_request_with_no_token_is_unauthorized_before_any_route_answers() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    for request in [
        "GET /v1/nowhere",
        "DELETE /v1/herds",
        "GET /v1/pair",
        "GET /v1/herds/a%3Ab/log",
        "GET /v1/herds/alpha/log",
    ] {
        assert_eq!(
            refusal(&running, request, ""),
            (401, "unauthorized".into()),
            "{request}"
        );
    }
}

#[test]
fn the_log_upgrade_with_a_missing_or_unpaired_token_is_unauthorized() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let unpaired = bearer("not-a-paired-token") + UPGRADE;
    for headers in [UPGRADE.to_string(), unpaired] {
        assert_eq!(
            refusal(&running, "GET /v1/herds/alpha/log", &headers),
            (401, "unauthorized".into())
        );
    }
}

#[test]
fn each_refusal_before_an_upgrade_has_its_status() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let token = bearer(TOKEN);
    let upgrade = token.clone() + UPGRADE;
    let refused = [
        ("GET /v1/herds/a%3Ab/log", &upgrade, 400, "bad_herd_name"),
        ("GET /v1/herds/a%5Cb/log", &upgrade, 400, "bad_herd_name"),
        (
            "GET /v1/herds/%2Ehidden/log",
            &upgrade,
            400,
            "bad_herd_name",
        ),
        ("GET /v1/nowhere", &token, 404, "not_found"),
        ("DELETE /v1/herds", &token, 405, "method_not_allowed"),
        ("GET /v1/herds/alpha/log", &token, 426, "bad_message"),
    ];
    for (request, headers, status, code) in refused {
        assert_eq!(
            refusal(&running, request, headers),
            (status, code.to_string()),
            "{request}"
        );
    }
}

/// A log that fails every call.
struct Failing;

impl HerdLog for Failing {
    fn append(&self, _: &str, _: &str, _: Value) -> Result<Appended, LogError> {
        Err(LogError::Internal("disk gone".into()))
    }

    fn read_after(&self, _: &str, _: u64) -> Result<Vec<Event>, LogError> {
        Err(LogError::Internal("disk gone".into()))
    }

    fn snapshot(&self, _: &str) -> Result<Snapshot, LogError> {
        Err(LogError::Internal("disk gone".into()))
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        Err(LogError::Internal("disk gone".into()))
    }

    fn compact(&self, _: &str, _: u64) -> Result<(), LogError> {
        Err(LogError::Internal("disk gone".into()))
    }
}

#[test]
fn a_failing_log_answers_500_internal() {
    let dir = TempDir::new().unwrap();
    let running = serve_with_token(dir.path(), Arc::new(Failing), TOKEN);
    assert_eq!(
        refusal(&running, "GET /v1/herds", &bearer(TOKEN)),
        (500, "internal".into())
    );
}

#[test]
fn the_identity_is_written_whole_under_its_own_names() {
    let dir = TempDir::new().unwrap();
    Identity::load_or_create(dir.path()).unwrap();
    assert_eq!(
        file_names(dir.path()),
        ["cert.pem", "identity.lock", "key.pem"]
    );
}

#[test]
fn first_starts_at_once_make_one_matching_pair() {
    let dir = TempDir::new().unwrap();
    let starts = 4;
    let barrier = std::sync::Barrier::new(starts);
    let fingerprints: Vec<[u8; 32]> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..starts)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    let identity = Identity::load_or_create(dir.path()).unwrap();
                    identity.server_config().unwrap();
                    identity.fingerprint
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let kept = Identity::load_or_create(dir.path()).unwrap().fingerprint;
    assert!(fingerprints.iter().all(|f| *f == kept));
}

#[test]
fn an_older_binarys_temps_are_left_alone_by_a_first_start() {
    let dir = TempDir::new().unwrap();
    let theirs = ["key.pem.tmp", "cert.pem.tmp"].map(|name| dir.path().join(name));
    for temp in &theirs {
        std::fs::write(temp, "theirs").unwrap();
    }
    Identity::load_or_create(dir.path()).unwrap();
    for temp in &theirs {
        assert_eq!(std::fs::read_to_string(temp).unwrap(), "theirs");
    }
}

#[test]
fn temps_a_killed_first_start_left_are_gone_after_the_next() {
    let dir = TempDir::new().unwrap();
    for name in ["key.pem", "cert.pem"] {
        std::fs::write(dir.path().join(new_temp(name)), "half").unwrap();
    }
    Identity::load_or_create(dir.path()).unwrap();
    assert_eq!(
        file_names(dir.path()),
        ["cert.pem", "identity.lock", "key.pem"]
    );
}

/// A name a first start gives `name`'s temporary file.
fn new_temp(name: &str) -> String {
    format!("{name}.new-a1B2c3D4e5F6g7H8.tmp")
}

#[test]
fn a_first_start_leaves_files_it_did_not_name_alone() {
    let dir = TempDir::new().unwrap();
    let backups = ["my-backup", "backup", "new-backup", "new-my-backup-of-it"]
        .iter()
        .flat_map(|aside| ["key.pem", "cert.pem"].map(|name| format!("{name}.{aside}.tmp")))
        .map(|name| dir.path().join(name))
        .collect::<Vec<_>>();
    for backup in &backups {
        std::fs::write(backup, "moved aside").unwrap();
    }
    Identity::load_or_create(dir.path()).unwrap();
    for backup in &backups {
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "moved aside");
    }
}

fn refused_start(dir: &Path) -> String {
    Identity::load_or_create(dir).err().unwrap().to_string()
}

#[test]
fn a_lone_half_beside_its_other_halfs_temp_is_called_a_failed_first_start_and_renaming_it_starts() {
    for (kept, lost) in [("cert.pem", "key.pem"), ("key.pem", "cert.pem")] {
        for temp in [format!("{lost}.tmp"), new_temp(lost)] {
            let dir = TempDir::new().unwrap();
            let made = Identity::load_or_create(dir.path()).unwrap().fingerprint;
            std::fs::rename(dir.path().join(lost), dir.path().join(&temp)).unwrap();
            let refused = refused_start(dir.path());
            assert!(
                refused.contains(&format!("holds {kept} but not {lost}; {temp} beside it"))
                    && refused.contains("failed first start")
                    && refused.contains(&format!("rename it to {lost}")),
                "{refused}"
            );
            std::fs::rename(dir.path().join(&temp), dir.path().join(lost)).unwrap();
            let started = Identity::load_or_create(dir.path()).unwrap();
            assert_eq!(started.fingerprint, made);
        }
    }
}

#[test]
fn a_half_lost_after_a_good_start_is_to_be_restored_whatever_stale_temp_is_beside_it() {
    let other = TempDir::new().unwrap();
    Identity::load_or_create(other.path()).unwrap();
    for (kept, lost) in [("cert.pem", "key.pem"), ("key.pem", "cert.pem")] {
        let whole = std::fs::read(other.path().join(lost)).unwrap();
        for stale in [whole.as_slice(), b"half"] {
            let dir = TempDir::new().unwrap();
            std::fs::write(dir.path().join(format!("{lost}.tmp")), stale).unwrap();
            Identity::load_or_create(dir.path()).unwrap();
            // As when an older binary made the pair after a start of this one was killed.
            std::fs::write(dir.path().join(new_temp(lost)), stale).unwrap();
            std::fs::remove_file(dir.path().join(lost)).unwrap();
            let refused = refused_start(dir.path());
            assert!(
                refused.contains(&format!("holds {kept} but not {lost}; restore it"))
                    && !refused.contains("failed first start"),
                "{refused}"
            );
        }
    }
}

#[test]
fn a_lone_certificate_or_key_refuses_start_and_is_left_as_it_was() {
    for (kept, lost) in [("cert.pem", "key.pem"), ("key.pem", "cert.pem")] {
        let dir = TempDir::new().unwrap();
        Identity::load_or_create(dir.path()).unwrap();
        std::fs::remove_file(dir.path().join(lost)).unwrap();
        let before = std::fs::read(dir.path().join(kept)).unwrap();
        let refused = Identity::load_or_create(dir.path())
            .err()
            .unwrap()
            .to_string();
        assert!(
            refused.contains(&format!("holds {kept} but not {lost}; restore it"))
                && !refused.contains("failed first start"),
            "{refused}"
        );
        assert_eq!(std::fs::read(dir.path().join(kept)).unwrap(), before);
        assert!(!dir.path().join(lost).exists());
    }
}

#[test]
fn a_certificate_other_than_the_pinned_one_is_refused_before_the_token_is_sent() {
    let dir = TempDir::new().unwrap();
    let imposter = Identity::load_or_create(&dir.path().join("imposter")).unwrap();
    let paired = Identity::load_or_create(&dir.path().join("paired")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let tls = imposter.server_config().unwrap();
    let heard = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let conn = rustls::ServerConnection::new(tls).unwrap();
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        let mut plaintext = Vec::new();
        let _ = stream.read_to_end(&mut plaintext);
        plaintext
    });
    let refused = RemoteLog::new(addr.into(), Certificate::Pinned(paired.fingerprint), TOKEN)
        .unwrap()
        .herds();
    let wording = "unexpected error: the server's certificate isn't the paired one";
    assert_eq!(refused, Err(LogError::Transport(wording.into())));
    assert_eq!(heard.join().unwrap(), Vec::<u8>::new());
}

type ServedTls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// A fake authority that hands each connection in turn to `serve`.
fn authority_serving(
    dir: &Path,
    mut serve: impl FnMut(ServedTls) + Send + 'static,
) -> (Address, Certificate) {
    let identity = Identity::load_or_create(dir).unwrap();
    let tls = identity.server_config().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for tcp in listener.incoming() {
            let conn = rustls::ServerConnection::new(tls.clone()).unwrap();
            serve(rustls::StreamOwned::new(conn, tcp.unwrap()));
        }
    });
    (addr.into(), Certificate::Pinned(identity.fingerprint))
}

/// A fake authority that takes each connection's handshake and request, then never answers.
fn stalling_authority(dir: &Path) -> (Address, Certificate) {
    authority_serving(dir, |mut stream| {
        let _ = stream.read_to_end(&mut Vec::new());
    })
}

/// A fake authority that upgrades each connection and reads its frames, but never sends one.
fn authority_stalling_once_upgraded(dir: &Path) -> (Address, Certificate) {
    authority_serving(dir, |stream| {
        let mut socket = tungstenite::accept(stream).unwrap();
        while socket.read().is_ok() {}
    })
}

/// A fake authority that reads frames in the groups `reads` gives for each
/// connection in turn, and sends each group's answers only once it has all of it.
fn authority_answering_batches(
    dir: &Path,
    connections: Vec<Vec<(usize, Vec<Value>)>>,
) -> RemoteLog {
    let mut connections = connections.into_iter();
    let (address, certificate) = authority_serving(dir, move |stream| {
        let mut socket = tungstenite::accept(stream).unwrap();
        for (reads, answers) in connections.next().expect("no more connections") {
            for _ in 0..reads {
                socket.read().unwrap();
            }
            for answer in answers {
                socket.send(text_message(&answer)).unwrap();
            }
        }
    });
    RemoteLog::new(address, certificate, TOKEN).unwrap()
}

fn numbered_writes(numbers: std::ops::RangeInclusive<u64>) -> Vec<crate::herd_log::Write> {
    let write = |n| crate::herd_log::Write {
        id: format!("w-{n}"),
        body: json!(n),
    };
    numbers.map(write).collect()
}

fn ack(seq: u64) -> Value {
    json!({"type": "ack", "write_id": format!("w-{seq}"), "seq": seq, "duplicate": false})
}

#[test]
fn a_batch_is_sent_before_any_of_it_is_answered_and_the_next_over_the_same_connection() {
    let dir = TempDir::new().unwrap();
    let in_turn = vec![ack(1), ack(2), ack(3)];
    let remote = authority_answering_batches(
        dir.path(),
        vec![vec![(3, in_turn), (2, vec![ack(5), ack(4)])]],
    );
    let mut batches = remote.batches("alpha");
    for numbers in [1..=3, 4..=5] {
        let answers = batches.append(&numbered_writes(numbers.clone()));
        let new: Vec<_> = numbers.map(|seq| Ok(Appended::New(seq))).collect();
        assert_eq!(answers, new);
    }
}

#[test]
fn each_event_of_a_batch_cut_short_has_its_own_answer_and_the_next_opens_another_connection() {
    let dir = TempDir::new().unwrap();
    let limited = json!({
        "type": "error", "code": "rate_limited", "write_id": "w-2", "retry_after_ms": 50,
    });
    let suspended = json!({"type": "error", "code": "account_suspended", "message": "m"});
    let remote = authority_answering_batches(
        dir.path(),
        vec![
            vec![(4, vec![ack(1), limited])],
            vec![(2, vec![ack(3), suspended])],
        ],
    );
    let mut batches = remote.batches("alpha");

    let answers = batches.append(&numbered_writes(1..=4));

    assert_eq!(answers.len(), 4);
    assert_eq!(answers[0], Ok(Appended::New(1)));
    let limited = LogError::RateLimited {
        write_id: "w-2".into(),
        retry_after_ms: 50,
    };
    assert_eq!(answers[1], Err(limited));
    for unanswered in &answers[2..] {
        assert!(
            matches!(unanswered, Err(LogError::Transport(_))),
            "{unanswered:?}"
        );
    }
    let answers = batches.append(&numbered_writes(3..=4));
    assert_eq!(answers[0], Ok(Appended::New(3)));
    let suspended = LogError::AccountSuspended {
        message: "m".into(),
    };
    assert_eq!(answers[1], Err(suspended));
}

const SHORT_ANSWER: Duration = Duration::from_millis(500);

#[test]
fn pairing_with_an_authority_that_stalls_after_the_handshake_says_it_is_unreachable() {
    let dir = TempDir::new().unwrap();
    let (address, certificate) = stalling_authority(dir.path());
    let Certificate::Pinned(pin) = certificate else {
        unreachable!()
    };
    let address = address.waiting_at_most(SHORT_ANSWER);
    let pairing = Pairing::connect(address, Some(pin)).unwrap();
    assert_eq!(
        pairing.pair("ABCD-EFGH", "phone").unwrap_err().to_string(),
        "the authority is unreachable: it didn't answer within 500ms (transport)"
    );
}

#[test]
fn listing_the_herds_of_an_authority_that_stalls_says_it_is_unreachable_once() {
    let dir = TempDir::new().unwrap();
    let (address, certificate) = stalling_authority(dir.path());
    let address = address.waiting_at_most(SHORT_ANSWER);
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
    assert_eq!(
        remote.herds().unwrap_err().to_string(),
        "the authority is unreachable: it didn't answer within 500ms"
    );
}

/// An address whose host resolves to each of `answers` in turn, then to the last one for good, and the lookups made.
fn resolving(answers: &[&[SocketAddr]]) -> (Address, Arc<AtomicUsize>) {
    let lookups = Arc::new(AtomicUsize::new(0));
    let counted = lookups.clone();
    let answers: Vec<Vec<SocketAddr>> = answers.iter().map(|answer| answer.to_vec()).collect();
    let lookup = move || {
        let made = counted.fetch_add(1, Ordering::SeqCst);
        Ok(answers[made.min(answers.len() - 1)].clone())
    };
    let address = Address::looked_up_by("authority.test:7443", Arc::new(lookup)).unwrap();
    (address, lookups)
}

/// Another machine, which takes connections on the authority's port but has its own certificate.
fn stranger(dir: &Path) -> SocketAddr {
    stalling_authority(dir).0.sockets()[0]
}

/// A machine that reads the start of each connection, then has `answer` write what it says; it keeps the connection open unless `answer` takes it down.
fn answering(answer: impl Fn(&mut TcpStream, &[u8]) + Send + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for tcp in listener.incoming() {
            let mut tcp = tcp.unwrap();
            let mut hello = vec![0; 16 << 10];
            let read = tcp.read(&mut hello).unwrap_or(0);
            answer(&mut tcp, &hello[..read]);
            let _ = tcp.read_to_end(&mut Vec::new());
        }
    });
    addr
}

/// A machine that stops in the middle of its first TLS record.
fn stalling_in_a_record() -> SocketAddr {
    answering(|tcp, _| drop(tcp.write_all(&[0x16, 3, 3, 0, 0x40, 2])))
}

/// A machine with the authority's own certificate, in `dir`, that holds back the last byte of its side of the handshake.
fn stalling_before_its_last_byte(dir: &Path) -> SocketAddr {
    let tls = Identity::load_or_create(dir)
        .unwrap()
        .server_config()
        .unwrap();
    answering(move |tcp, mut hello| {
        let mut conn = rustls::ServerConnection::new(tls.clone()).unwrap();
        while !hello.is_empty() {
            conn.read_tls(&mut hello).unwrap();
        }
        conn.process_new_packets().unwrap();
        let mut flight = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut flight).unwrap();
        }
        assert!(flight.len() > 500, "no certificate in {flight:?}");
        drop(tcp.write_all(&flight[..flight.len() - 1]));
    })
}

/// What a log says, and how long it took, when its kept address refuses and the lookup finds only `found`, which must not be kept.
fn refused_then_finding(found: SocketAddr, certificate: Certificate) -> (String, Duration) {
    refused_then_finding_all(&[found], certificate)
}

fn refused_then_finding_all(found: &[SocketAddr], certificate: Certificate) -> (String, Duration) {
    let kept = REFUSING.parse().unwrap();
    let (address, lookups) = resolving(&[&[kept], found]);
    let address = address.waiting_at_most(SHORT_ANSWER);
    let remote = RemoteLog::new(address.clone(), certificate, TOKEN).unwrap();
    let started = Instant::now();
    let failed = remote.herds().unwrap_err();
    let took = started.elapsed();
    assert!(matches!(failed, LogError::Transport(_)), "{failed:?}");
    assert_eq!(address.sockets(), [kept], "{failed}");
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
    (failed.to_string(), took)
}

const UNPAIRED: Certificate = Certificate::Pinned([0; 32]);

#[test]
fn a_found_address_that_refuses_is_not_kept() {
    refused_then_finding("127.0.0.3:0".parse().unwrap(), UNPAIRED);
}

#[test]
fn a_found_address_that_closes_the_handshake_is_not_kept() {
    let closes = answering(|tcp, _| drop(tcp.shutdown(std::net::Shutdown::Both)));
    let (said, _) = refused_then_finding(closes, UNPAIRED);
    assert_eq!(
        said,
        "the authority is unreachable: it closed the connection during the TLS handshake"
    );
}

#[test]
fn a_found_address_that_says_goodbye_during_the_handshake_is_not_kept() {
    // rustls ignores a close_notify it can't authenticate yet.
    let close_notify = [0x15, 3, 3, 0, 2, 1, 0];
    let leaves = answering(move |tcp, _| drop(tcp.write_all(&close_notify)));
    let (said, _) = refused_then_finding(leaves, UNPAIRED);
    assert_eq!(said, UNFINISHED);
}

#[test]
fn a_found_address_that_speaks_no_tls_is_not_kept() {
    let portal = answering(|tcp, _| drop(tcp.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")));
    let (said, _) = refused_then_finding(portal, UNPAIRED);
    assert!(said.contains("corrupt message"), "{said}");
}

#[test]
fn a_found_address_with_another_certificate_is_not_kept() {
    let dir = TempDir::new().unwrap();
    let (said, _) = refused_then_finding(stranger(dir.path()), UNPAIRED);
    assert!(said.contains("certificate isn't the paired one"), "{said}");
}

#[test]
fn a_found_address_that_stays_silent_is_not_kept() {
    let (said, _) = refused_then_finding(answering(|_, _| {}), UNPAIRED);
    assert_eq!(
        said,
        "the authority is unreachable: it accepted the connection but never answered"
    );
}

const UNFINISHED: &str =
    "the authority is unreachable: it didn't finish the TLS handshake within 500ms";

#[test]
fn a_found_address_that_stalls_partway_through_the_handshake_is_not_kept() {
    let (said, _) = refused_then_finding(stalling_in_a_record(), UNPAIRED);
    assert_eq!(said, UNFINISHED);

    let dir = TempDir::new().unwrap();
    let paired = Identity::load_or_create(dir.path()).unwrap().fingerprint;
    let stalls = stalling_before_its_last_byte(dir.path());
    let (said, _) = refused_then_finding(stalls, Certificate::Pinned(paired));
    assert_eq!(said, UNFINISHED);
}

#[test]
fn a_found_address_that_drips_its_handshake_is_given_up_within_the_bound() {
    let drips = answering(|tcp, _| {
        let _ = tcp.write_all(&[0x16, 3, 3, 4, 0]);
        for _ in 0..1024 {
            std::thread::sleep(Duration::from_millis(20));
            if tcp.write_all(&[2]).is_err() {
                break;
            }
        }
    });
    let (said, took) = refused_then_finding(drips, UNPAIRED);
    assert_eq!(said, UNFINISHED);
    assert!(took < Duration::from_secs(10), "took {took:?}");
}

#[test]
fn the_addresses_one_lookup_finds_share_the_bound() {
    let stall = [stalling_in_a_record(), stalling_in_a_record()];
    let (said, _) = refused_then_finding_all(&stall, UNPAIRED);
    assert_eq!(said, UNFINISHED.replace("500ms", "250ms"));
}

#[test]
fn a_found_authority_waits_as_long_after_the_handshake_as_any() {
    let dir = TempDir::new().unwrap();
    let running = serving_one_event(dir.path());
    let (address, _) = resolving(&[&[REFUSING.parse().unwrap()], &[running.addrs()[0]]]);
    let certificate = Certificate::Pinned(running.fingerprint());
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();

    let (found, kept) = (remote.tls_stream().unwrap(), remote.tls_stream().unwrap());

    for timeout in [TcpStream::read_timeout, TcpStream::write_timeout] {
        assert_eq!(timeout(&found.sock).unwrap(), timeout(&kept.sock).unwrap());
    }
}

#[test]
fn pairing_with_an_authority_that_stalls_partway_through_the_handshake_says_so() {
    let dir = TempDir::new().unwrap();
    for stalls in [
        stalling_in_a_record(),
        stalling_before_its_last_byte(dir.path()),
    ] {
        let address = Address::from(stalls).waiting_at_most(SHORT_ANSWER);
        let failed = Pairing::connect(address, None).err().unwrap();
        assert_eq!(failed.to_string(), UNFINISHED);
    }
}

/// An authority holding event 1 of alpha.
fn serving_one_event(dir: &Path) -> Running {
    let (log, running) = served_log(dir);
    log.append("alpha", "w1", json!(1)).unwrap();
    running
}

fn assert_event_1(followed: Result<Followed, LogError>) {
    assert!(
        matches!(&followed, Ok(Followed::Event(event)) if event.seq == 1),
        "{followed:?}"
    );
}

/// Nothing can listen on port 0, and 127.0.0.2 refuses it even under WSL2's mirrored networking.
const REFUSING: &str = "127.0.0.2:0";

#[test]
fn an_authority_whose_host_moved_is_looked_up_again_and_reached_from_then_on() {
    let dir = TempDir::new().unwrap();
    let running = serve_with_token(dir.path(), Arc::new(InProcessLog::new(bodies)), TOKEN);
    let (address, lookups) = resolving(&[&[REFUSING.parse().unwrap()], &[running.addrs()[0]]]);
    let certificate = Certificate::Pinned(running.fingerprint());
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
    let mut follower = remote.follow("alpha", 0);

    remote.append("alpha", "w1", json!(1)).unwrap();
    assert_eq!(lookups.load(Ordering::SeqCst), 2);

    assert!(matches!(follower.next(), Ok(Followed::Event(event)) if event.seq == 1));
    remote.herds().unwrap();
    assert_eq!(lookups.load(Ordering::SeqCst), 2, "the new address is kept");
}

#[test]
fn a_follower_looks_its_moved_authority_up_again() {
    let dir = TempDir::new().unwrap();
    let running = serving_one_event(dir.path());
    let (address, _) = resolving(&[&[REFUSING.parse().unwrap()], &[running.addrs()[0]]]);
    let certificate = Certificate::Pinned(running.fingerprint());
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();

    assert_event_1(remote.follow("alpha", 0).next());
}

/// A passing outage, such as a VPN's, while the lookup names another machine.
#[cfg(unix)]
fn returns_to_its_authority_after_a_lookup_named(stranger: SocketAddr) {
    use std::os::fd::AsRawFd;
    let dir = TempDir::new().unwrap();
    let running = serving_one_event(dir.path());
    let down = bound_but_closed();
    let kept = down.local_addr().unwrap();
    let (address, lookups) = resolving(&[&[kept], &[stranger]]);
    let certificate = Certificate::Pinned(running.fingerprint());
    let address = address.waiting_at_most(SHORT_ANSWER);
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
    let mut follower = remote.follow("alpha", 0);
    assert!(matches!(follower.next(), Err(LogError::Transport(_))));
    assert_eq!(lookups.load(Ordering::SeqCst), 2);

    assert_eq!(unsafe { libc::listen(down.as_raw_fd(), 16) }, 0);
    relaying_to(down, running.addrs()[0]);

    assert_event_1(follower.next());
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
}

#[test]
#[cfg(unix)]
fn a_follower_returns_to_its_authority_after_a_lookup_named_a_stranger() {
    let other = TempDir::new().unwrap();
    returns_to_its_authority_after_a_lookup_named(stranger(other.path()));
}

#[test]
#[cfg(unix)]
fn a_follower_returns_to_its_authority_after_a_lookup_named_a_machine_that_stalls() {
    returns_to_its_authority_after_a_lookup_named(stalling_in_a_record());
}

/// A socket holding a port of 127.0.0.1 that refuses connections until it is listened on.
#[cfg(unix)]
fn bound_but_closed() -> TcpListener {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0);
    let socket = unsafe { TcpListener::from_raw_fd(fd) };
    let mut at: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    at.sin_family = libc::AF_INET as libc::sa_family_t;
    at.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
    let size = std::mem::size_of_val(&at) as libc::socklen_t;
    let bound = unsafe { libc::bind(fd, (&raw const at).cast(), size) };
    assert_eq!(bound, 0);
    socket
}

/// Hands every connection `listener` takes on to `to`.
#[cfg(unix)]
fn relaying_to(listener: TcpListener, to: SocketAddr) {
    std::thread::spawn(move || {
        for near in listener.incoming() {
            let (near, far) = (near.unwrap(), TcpStream::connect(to).unwrap());
            relay(near.try_clone().unwrap(), far.try_clone().unwrap());
            relay(far, near);
        }
    });
}

#[test]
fn a_lookup_that_names_a_stranger_changes_nothing_kept_and_the_next_one_still_counts() {
    let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let running = serving_one_event(dir.path());
    let kept = REFUSING.parse().unwrap();
    let (address, lookups) =
        resolving(&[&[kept], &[stranger(other.path())], &[running.addrs()[0]]]);
    let certificate = Certificate::Pinned(running.fingerprint());
    let remote = RemoteLog::new(address.clone(), certificate, TOKEN).unwrap();
    let mut followers = [remote.follow("alpha", 0), remote.follow("alpha", 0)];

    assert!(matches!(remote.herds(), Err(LogError::Transport(_))));
    assert_eq!(address.sockets(), [kept]);

    for follower in &mut followers {
        assert_event_1(follower.next());
    }
    assert_eq!(address.sockets(), running.addrs());
    assert_eq!(lookups.load(Ordering::SeqCst), 3, "the followers share it");
}

#[test]
fn only_the_address_that_proved_to_be_the_authority_is_kept() {
    let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let running = serving_one_event(dir.path());
    let found = [stranger(other.path()), running.addrs()[0]];
    let (address, _) = resolving(&[&[REFUSING.parse().unwrap()], &found]);
    let certificate = Certificate::Pinned(running.fingerprint());
    let remote = RemoteLog::new(address.clone(), certificate, TOKEN).unwrap();

    assert_event_1(remote.follow("alpha", 0).next());
    assert_eq!(address.sockets(), running.addrs());
}

#[test]
fn a_follower_looks_an_unreachable_authority_up_once_a_round() {
    let refusing = REFUSING.parse().unwrap();
    let (address, lookups) = resolving(&[&[refusing]]);
    let remote = RemoteLog::new(address, Certificate::Pinned([0; 32]), TOKEN).unwrap();
    let mut follower = remote.follow("alpha", 0);

    for looked_up in [2, 3] {
        assert!(matches!(follower.next(), Err(LogError::Transport(_))));
        assert_eq!(lookups.load(Ordering::SeqCst), looked_up);
    }
}

/// Asserts `failed` is the transport error of an authority that gave no answer within `bound`.
fn assert_no_answer_within<T: std::fmt::Debug>(failed: Result<T, LogError>, bound: &str) {
    let failed = failed.unwrap_err();
    assert!(matches!(failed, LogError::Transport(_)), "{failed:?}");
    assert_eq!(
        failed.to_string(),
        format!("the authority is unreachable: it didn't answer within {bound}")
    );
}

#[test]
fn a_websocket_upgrade_that_is_never_answered_says_the_authority_is_unreachable() {
    let dir = TempDir::new().unwrap();
    let (address, certificate) = stalling_authority(dir.path());
    let address = address.waiting_at_most(SHORT_ANSWER);
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
    assert_no_answer_within(remote.open("alpha", None).map(drop), "500ms");
}

#[test]
fn a_write_that_is_never_acked_says_the_authority_is_unreachable() {
    let dir = TempDir::new().unwrap();
    let (address, certificate) = authority_stalling_once_upgraded(dir.path());
    let address = address.waiting_at_most(SHORT_ANSWER);
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
    assert_no_answer_within(remote.append("alpha", "w-1", json!(1)), "500ms");
}

#[test]
fn a_write_the_authority_never_reads_says_it_is_unreachable() {
    let dir = TempDir::new().unwrap();
    let mut unread = Vec::new();
    let (address, certificate) = authority_serving(dir.path(), move |stream| {
        unread.push(tungstenite::accept(stream).unwrap());
    });
    let address = address.waiting_at_most(SHORT_ANSWER);
    let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
    // More than the two sockets' buffers hold.
    let body = json!("x".repeat(32 << 20));
    assert_no_answer_within(remote.append("alpha", "w-1", body), "500ms");
}

#[test]
fn a_follow_whose_ping_goes_unanswered_says_the_authority_is_unreachable() {
    for follow in [RemoteLog::follow, RemoteLog::follow_as_host] {
        let dir = TempDir::new().unwrap();
        let (address, certificate) = authority_stalling_once_upgraded(dir.path());
        let remote = RemoteLog::new(address, certificate, TOKEN).unwrap();
        let mut follower = follow(&remote, "alpha", 0).pinging_after(SHORT_PING_AFTER);
        assert_no_answer_within(follower.read_frame(), "300ms");
    }
}

#[test]
fn an_authority_that_hangs_up_during_the_handshake_keeps_its_own_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        tcp.shutdown(std::net::Shutdown::Write).unwrap();
        let _ = tcp.read_to_end(&mut Vec::new());
    });
    let remote = RemoteLog::new(addr.into(), Certificate::Pinned([0; 32]), TOKEN).unwrap();
    assert_eq!(
        remote.herds().unwrap_err().to_string(),
        "the authority is unreachable: unexpected end of file"
    );
}

/// A ledger of one unretired member per herd in `herds`, stamped `host`.
fn live_in(herds: &[&str], host: Option<&str>) -> BTreeMap<String, AgentRecord> {
    let member = |herd: &&str| {
        let record = json!({
            "name": format!("{herd}-1"), "pane_id": "p", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "retired": false, "herd": herd, "host": host,
        });
        (format!("{herd}-1"), serde_json::from_value(record).unwrap())
    };
    herds.iter().map(member).collect()
}

fn joining(
    running: &Running,
    config_dir: &Path,
    live: &[&str],
    typed: &str,
) -> (anyhow::Result<()>, String) {
    joining_as(running, config_dir, &live_in(live, None), typed, false)
}

/// Joins `running` with `--pin` set to its own fingerprint, as `pair` prints it.
fn joining_as(
    running: &Running,
    config_dir: &Path,
    members: &BTreeMap<String, AgentRecord>,
    typed: &str,
    host: bool,
) -> (anyhow::Result<()>, String) {
    let pin = super::hex(&running.fingerprint());
    joining_pinned(running, config_dir, members, typed, host, Some(&pin))
}

fn joining_pinned(
    running: &Running,
    config_dir: &Path,
    members: &BTreeMap<String, AgentRecord>,
    typed: &str,
    host: bool,
    pin: Option<&str>,
) -> (anyhow::Result<()>, String) {
    let device = Some("laptop-2");
    joining_named(running, config_dir, members, typed, host, pin, device)
}

/// Joins as `device`, or with no `--device` when `None`; the state dir is `config_dir` too.
fn joining_named(
    running: &Running,
    config_dir: &Path,
    members: &BTreeMap<String, AgentRecord>,
    typed: &str,
    host: bool,
    pin: Option<&str>,
    device: Option<&str>,
) -> (anyhow::Result<()>, String) {
    let url = format!("https://{}", running.addrs()[0]);
    let mut out = Vec::new();
    let joined = join::join(
        &join::Join {
            url: &url,
            device,
            config_dir,
            state: config_dir,
            members,
            members_now: &|| Ok(members.clone()),
            follow: &[],
            host,
            pin,
        },
        &mut typed.as_bytes(),
        &mut out,
    );
    (joined, String::from_utf8(out).unwrap())
}

#[test]
fn join_without_a_pin_refuses_a_self_signed_certificate_before_asking_for_the_code() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let presented = super::hex(&running.fingerprint());
    for host in [false, true] {
        let laptop = TempDir::new().unwrap();
        let (joined, said) =
            joining_pinned(&running, laptop.path(), &BTreeMap::new(), "", host, None);
        let refusal = format!("{:#}", joined.unwrap_err());
        assert!(
            refusal.contains("doesn't chain to a root this machine trusts"),
            "{refusal}"
        );
        assert!(refusal.contains("loopherd authority pair"), "{refusal}");
        assert!(refusal.contains("--pin"), "{refusal}");
        assert!(!refusal.contains(&presented), "{refusal}");
        assert!(!said.contains(&presented), "{said}");
        assert!(!said.contains("pairing code"), "{said}");
        assert!(!laptop.path().join("authority/client.json").exists());
    }
}

#[test]
fn join_takes_a_pin_of_64_hex_digits_in_either_case_and_refuses_any_other() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let pin = super::hex(&running.fingerprint());
    for bad in [
        &pin[..62],
        &format!("{pin}00"),
        &format!("+{}", &pin[1..]),
        "",
        &format!("{}zz", &pin[..62]),
    ] {
        let laptop = TempDir::new().unwrap();
        let (joined, said) = joining_pinned(
            &running,
            laptop.path(),
            &BTreeMap::new(),
            "",
            false,
            Some(bad),
        );
        let refusal = format!("{:#}", joined.unwrap_err());
        assert!(refusal.contains("64 hex"), "{bad:?}: {refusal}");
        assert!(!said.contains("pairing code"), "{said}");
    }
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let laptop = TempDir::new().unwrap();
    let upper = pin.to_uppercase();
    let (joined, said) = joining_pinned(
        &running,
        laptop.path(),
        &BTreeMap::new(),
        &format!("{code}\n"),
        false,
        Some(&upper),
    );
    joined.unwrap();
    let client_json: Value = serde_json::from_str(
        &std::fs::read_to_string(laptop.path().join("authority/client.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(client_json["pin"], pin, "{said}");
}

#[test]
fn join_refuses_a_certificate_other_than_the_pin_without_sending_the_code() {
    let dir = TempDir::new().unwrap();
    let laptop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let presented = super::hex(&running.fingerprint());
    let other = "ab".repeat(32);
    let (joined, said) = joining_pinned(
        &running,
        laptop.path(),
        &BTreeMap::new(),
        "",
        false,
        Some(&other),
    );
    let refusal = format!("{:#}", joined.unwrap_err());
    assert!(refusal.contains("isn't the one --pin names"), "{refusal}");
    assert!(refusal.contains("the code wasn't sent"), "{refusal}");
    assert!(!refusal.contains(&presented), "{refusal}");
    assert!(!said.contains(&presented), "{said}");
    assert!(!said.contains("pairing code"), "{said}");
    assert!(!laptop.path().join("authority/client.json").exists());
}

#[test]
fn join_pins_the_certificate_to_its_pin_and_keeps_the_token_owner_only_in_a_file_of_its_own() {
    let dir = TempDir::new().unwrap();
    let laptop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let (joined, said) = joining(&running, laptop.path(), &[], &format!("{code}\n"));
    joined.unwrap();
    let pin = super::hex(&running.fingerprint());
    assert!(said.contains("matches --pin"), "{said}");
    let file = laptop.path().join("authority/client.json");
    assert_eq!(platform::mode_of(&file).unwrap() & 0o777, 0o600);
    let client_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(client_json["device"], "laptop-2");
    assert_eq!(client_json["pin"], pin);
    assert_eq!(client_json.get("token"), None);
    let url = format!("https://{}", running.addrs()[0]);
    assert_eq!(client_json["url"], url);
    let file = laptop.path().join("authority/private/token.json");
    assert_eq!(platform::mode_of(&file).unwrap() & 0o777, 0o600);
    let dir = file.parent().unwrap();
    #[cfg(unix)]
    assert_eq!(platform::mode_of(dir).unwrap() & 0o777, 0o700);
    #[cfg(windows)]
    assert!(dir.is_dir());
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let token = kept["token"].as_str().unwrap();
    assert!(client(&running, token).herds().is_ok());
    assert!(super::joined(laptop.path()).unwrap().log.herds().is_ok());
    let config = laptop.path().join("config.toml");
    assert_eq!(crate::config::joined_authority(&config).unwrap(), Some(url));
    assert_eq!(
        crate::config::read(&config).unwrap().host.as_deref(),
        Some("laptop-2")
    );
}

/// A code from `dir`'s authority, as typed.
fn typed_code(dir: &TempDir) -> String {
    let issued = trust(dir.path()).issue(SystemTime::now(), None).unwrap();
    format!("{}\n", issued.code)
}

/// Defines `herd` on the machine configured in `config_dir`.
fn define_herd(config_dir: &Path, herd: &str) {
    use crate::authority::Herds;
    let herds = crate::herd::FileHerds::new(config_dir);
    herds
        .create(herd, "repo = \"/r\"\n", &[], &|| Ok(()))
        .unwrap();
}

#[test]
fn a_join_leaves_live_members_of_this_machines_herds_and_of_no_herd_alone() {
    let dir = TempDir::new().unwrap();
    let laptop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    define_herd(laptop.path(), "alpha");
    let mut live = live_in(&["alpha", "loner"], None);
    live.get_mut("loner-1").unwrap().herd = None;

    let (joined, said) = joining_as(&running, laptop.path(), &live, &typed_code(&dir), false);

    joined.unwrap();
    assert!(said.contains("joined https://"), "{said}");
}

#[test]
fn a_join_with_no_device_never_changes_the_label_private_members_carry_or_lack() {
    let dir = TempDir::new().unwrap();
    // Else the authority's own device takes the hostname.
    std::fs::write(dir.path().join("config.toml"), "host = \"server\"\n").unwrap();
    let (_log, running) = served_log(dir.path());
    let pin = super::hex(&running.fingerprint());
    let hostname = join::default_device_name().unwrap();
    // Named apart from the hostname in config.toml, and from nothing but the hostname.
    for (config, label) in [("host = \"desk-2\"\n", "desk-2"), ("", hostname.as_str())] {
        for carried in [Some(label), None] {
            let laptop = TempDir::new().unwrap();
            std::fs::write(laptop.path().join("config.toml"), config).unwrap();
            define_herd(laptop.path(), "alpha");
            let live = live_in(&["alpha"], carried);
            let code = typed_code(&dir);
            drop(trust(dir.path()).revoke(label));

            let (joined, said) = joining_named(
                &running,
                laptop.path(),
                &live,
                &code,
                false,
                Some(&pin),
                None,
            );

            joined.unwrap_or_else(|e| panic!("{label} {carried:?}: {e:#}"));
            assert!(said.contains(&format!(" as {label}\n")), "{said}");
            assert_eq!(join::host_label(Some(laptop.path())).unwrap(), label);
            assert_eq!(super::joined(laptop.path()).unwrap().device, label);
        }
    }
}

#[test]
fn a_join_whose_device_would_change_the_label_private_members_carry_refuses_naming_them() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let pin = super::hex(&running.fingerprint());
    let laptop = TempDir::new().unwrap();
    let config = laptop.path().join("config.toml");
    std::fs::write(&config, "host = \"desk-2\"\n").unwrap();
    define_herd(laptop.path(), "alpha");
    let join = |members: &BTreeMap<String, AgentRecord>, code: &str, device: &str| {
        let device = Some(device);
        let config = laptop.path();
        joining_named(&running, config, members, code, false, Some(&pin), device)
    };
    let mut live = live_in(&["alpha", "loner"], Some("desk-2"));
    live.get_mut("loner-1").unwrap().herd = None;

    let (joined, said) = join(&live, "", "laptop-2");

    assert_eq!(
        format!("{:#}", joined.unwrap_err()),
        "joining as laptop-2 would leave this machine's unretired members on desk-2 looking \
         hosted elsewhere: alpha-1, loner-1; retire them, or join with --device desk-2"
    );
    assert_eq!(said, "");
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "host = \"desk-2\"\n"
    );
    let (joined, _) = join(&live, &typed_code(&dir), "desk-2");
    joined.unwrap();
}

#[test]
fn a_join_refuses_while_members_of_herds_followed_on_another_authority_run_here() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let old = "https://other.lan:7443";
    let laptop = TempDir::new().unwrap();
    let config = laptop.path().join("config.toml");
    let before = format!("authority = \"{old}\"\nhost = \"laptop-2\"\n");
    std::fs::write(&config, &before).unwrap();
    std::fs::create_dir_all(laptop.path().join("authority")).unwrap();
    let client = json!({"url": old, "device": "laptop-2", "token": "t"});
    std::fs::write(
        laptop.path().join("authority/client.json"),
        client.to_string(),
    )
    .unwrap();
    let key = super::pairing_key(laptop.path()).unwrap();
    let cursors = crate::joined::Place::new(laptop.path(), &key).cursors;
    std::fs::create_dir_all(&cursors).unwrap();
    std::fs::write(cursors.join("beta"), r#"{"cursor": 1, "state": {}}"#).unwrap();
    define_herd(laptop.path(), "alpha");
    let mut members = live_in(&["alpha", "beta"], Some("laptop-2"));

    let (joined, said) = joining_as(&running, laptop.path(), &members, "", false);

    let url = format!("https://{}", running.addrs()[0]);
    assert_eq!(
        format!("{:#}", joined.unwrap_err()),
        format!(
            "this machine runs members of {old}'s herds: beta-1; retire them before joining {url}"
        )
    );
    assert_eq!(said, "");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

    members.get_mut("beta-1").unwrap().retired = true;
    let (joined, _) = joining_as(&running, laptop.path(), &members, &typed_code(&dir), false);
    joined.unwrap();
}

#[test]
fn a_join_with_follow_refuses_to_leave_out_a_herd_whose_members_run_here() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let laptop = TempDir::new().unwrap();
    std::fs::write(laptop.path().join("config.toml"), "host = \"laptop-2\"\n").unwrap();
    saved_from(laptop.path(), &running.fingerprint(), "beta");
    let mut members = live_in(&["beta"], Some("laptop-2"));
    let (url, pin) = (
        format!("https://{}", running.addrs()[0]),
        super::hex(&running.fingerprint()),
    );
    let joining = |members: &BTreeMap<String, AgentRecord>, follow: &str, typed: &str| {
        let join = join::Join {
            url: &url,
            device: None,
            config_dir: laptop.path(),
            state: laptop.path(),
            members,
            members_now: &|| Ok(members.clone()),
            follow: &[follow.to_string()],
            host: false,
            pin: Some(&pin),
        };
        join::join(&join, &mut typed.as_bytes(), &mut Vec::new())
    };

    let refusal = format!("{:#}", joining(&members, "alpha", "").unwrap_err());
    assert!(
        refusal.contains("runs members of beta: beta-1;"),
        "{refusal}"
    );
    assert!(!laptop.path().join("authority/client.json").exists());

    members.get_mut("beta-1").unwrap().retired = true;
    let code = typed_code(&dir);
    let place =
        crate::joined::Place::of(laptop.path(), laptop.path(), Some(&running.fingerprint()));
    let starting = place.hold_start("beta").unwrap();
    let refusal = format!("{:#}", joining(&members, "alpha", &code).unwrap_err());
    assert!(refusal.contains("of beta is starting here"), "{refusal}");
    drop(starting);
    // Refused before the code was sent, so it isn't spent.
    joining(&members, "alpha", &code).unwrap();
    let refused = format!("{:#}", place.hold_start("beta").unwrap_err());
    assert!(refused.contains("doesn't follow a herd beta"), "{refused}");
    let config = crate::config::read(&laptop.path().join("config.toml")).unwrap();
    assert_eq!(config.follow, Some(["alpha".to_string()].into()));
}

#[test]
fn a_join_with_follow_keeps_the_list_shared_there_and_drops_one_written_for_serve() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let url = format!("https://{}", running.addrs()[0]);
    let pin = super::hex(&running.fingerprint());
    let joined = format!("authority = \"{url}\"\n");
    for (device, authority, shared_on, kept) in [
        ("rejoining", joined.as_str(), url.as_str(), true),
        ("edited", joined.as_str(), "serve", false),
        ("served", "", "serve", false),
    ] {
        let laptop = TempDir::new().unwrap();
        let config = laptop.path().join("config.toml");
        define_herd(laptop.path(), "gamma");
        let before = format!("{authority}shared_on = \"{shared_on}\"\n[shared]\ngamma = true\n");
        std::fs::write(&config, before).unwrap();
        let members = BTreeMap::new();
        let join = join::Join {
            url: &url,
            device: Some(device),
            config_dir: laptop.path(),
            state: laptop.path(),
            members: &members,
            members_now: &|| Ok(BTreeMap::new()),
            follow: &["alpha".to_string()],
            host: false,
            pin: Some(&pin),
        };
        let code = typed_code(&dir);
        join::join(&join, &mut code.as_bytes(), &mut Vec::new()).unwrap();

        let text = std::fs::read_to_string(&config).unwrap();
        let file = crate::config::read(&config).unwrap();
        assert_eq!(file.follow, Some(["alpha".to_string()].into()), "{text}");
        assert_eq!(file.shared.contains_key("gamma"), kept, "{text}");
        assert_eq!(text.contains("gamma"), kept, "{text}");
        assert!(text.contains(&format!("shared_on = \"{url}\"")), "{text}");
    }
}

/// Saves herd `herd`'s copy in `dir` as a join to the authority `key` tells apart leaves it.
fn saved_from(dir: &Path, key: &[u8; 32], herd: &str) -> std::path::PathBuf {
    let cursors = crate::joined::Place::new(dir, key).cursors;
    std::fs::create_dir_all(&cursors).unwrap();
    let cursor = cursors.join(herd);
    std::fs::write(
        &cursor,
        r#"{"cursor": 1, "state": {"herd": {"definition": ""}}}"#,
    )
    .unwrap();
    cursor
}

#[test]
fn a_join_after_the_pairing_was_removed_refuses_while_members_of_the_herds_it_followed_run() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let laptop = TempDir::new().unwrap();
    std::fs::write(laptop.path().join("config.toml"), "host = \"laptop-2\"\n").unwrap();
    saved_from(laptop.path(), &[3; 32], "beta");
    define_herd(laptop.path(), "alpha");
    // gamma's herd file is gone, and no authority ever had it.
    let mut members = live_in(&["alpha", "beta", "gamma"], Some("laptop-2"));

    let (joined, said) = joining_as(&running, laptop.path(), &members, "", false);

    let url = format!("https://{}", running.addrs()[0]);
    assert_eq!(
        format!("{:#}", joined.unwrap_err()),
        format!(
            "this machine runs members of herds it followed on an authority it has left: beta-1; \
             retire them before joining {url}"
        )
    );
    assert_eq!(said, "");
    assert!(!laptop.path().join("authority/client.json").exists());

    members.get_mut("beta-1").unwrap().retired = true;
    let (joined, _) = joining_as(&running, laptop.path(), &members, &typed_code(&dir), false);
    joined.unwrap();
}

#[test]
fn a_join_after_the_pairing_was_removed_goes_back_to_the_authority_of_the_members_running() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let laptop = TempDir::new().unwrap();
    std::fs::write(laptop.path().join("config.toml"), "host = \"laptop-2\"\n").unwrap();
    let saved = saved_from(laptop.path(), &running.fingerprint(), "beta");
    let members = live_in(&["beta"], Some("laptop-2"));

    let (joined, _) = joining_as(&running, laptop.path(), &members, &typed_code(&dir), false);

    joined.unwrap();
    assert!(saved.exists());
}

#[test]
fn a_herd_made_here_since_an_earlier_join_stays_private_when_the_rejoin_cant_list_the_herds() {
    let dir = TempDir::new().unwrap();
    let log = Arc::new(Cuttable::new(Arc::new(InProcessLog::new(bodies))));
    log.append("alpha", "w1", json!({"kind": "note"})).unwrap();
    let running = serve_with_token(dir.path(), log.clone(), TOKEN);
    log.cut(true);
    let laptop = TempDir::new().unwrap();
    let key = running.fingerprint();
    saved_from(laptop.path(), &key, "alpha");
    let kept = saved_from(laptop.path(), &key, "beta");
    define_herd(laptop.path(), "alpha");

    let (joined, said) = joining(&running, laptop.path(), &["alpha"], &typed_code(&dir));

    joined.unwrap();
    assert!(said.contains("herds weren't checked for names"), "{said}");
    let place = crate::joined::Place::of(laptop.path(), laptop.path(), Some(&key));
    assert!(place.is_own("alpha") && !place.follows("alpha"));
    assert!(kept.exists());

    // While joined, a copy means the followed herd came first, so a new token keeps it.
    saved_from(laptop.path(), &key, "alpha");
    trust(dir.path()).revoke("laptop-2").unwrap();
    let (joined, _) = joining(&running, laptop.path(), &[], &typed_code(&dir));
    joined.unwrap();
    assert!(place.follows("alpha"));
}

#[test]
fn a_join_refuses_a_herd_of_the_authoritys_that_a_herd_file_here_names_and_keeps_nothing() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "w1", json!({"kind": "note"})).unwrap();
    let laptop = TempDir::new().unwrap();
    define_herd(laptop.path(), "alpha");
    define_herd(laptop.path(), "mine");

    let (joined, _) = joining(&running, laptop.path(), &["alpha"], &typed_code(&dir));

    let refusal = format!("{:#}", joined.unwrap_err());
    let file = crate::joined::Place::of(laptop.path(), laptop.path(), None).defined_in("alpha");
    assert!(
        refusal.contains(&format!(
            "has a herd alpha, and so does this machine, in {}",
            file.display()
        )),
        "{refusal}"
    );
    assert!(
        refusal.contains("loopherd authority revoke laptop-2"),
        "{refusal}"
    );
    assert!(!refusal.contains("mine"), "{refusal}");
    assert!(!laptop.path().join("authority").exists());
    assert!(!laptop.path().join("config.toml").exists());

    std::fs::write(laptop.path().join("config.toml"), "follow = []\n").unwrap();
    trust(dir.path()).revoke("laptop-2").unwrap();
    let (joined, _) = joining(&running, laptop.path(), &["alpha"], &typed_code(&dir));
    joined.unwrap();
}

#[test]
fn rejoining_the_authority_an_earlier_loopherd_hosted_on_leaves_its_table_to_be_converted() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "laptop-2-adopt-1", json!({})).unwrap();
    let url = format!("https://{}", running.addrs()[0]);
    for host in [false, true] {
        let desktop = TempDir::new().unwrap();
        define_herd(desktop.path(), "alpha");
        let config = desktop.path().join("config.toml");
        std::fs::write(&config, format!("[authority]\nurl = \"{url}\"\n")).unwrap();
        let _ = trust(dir.path()).revoke("laptop-2");
        let live = live_in(&["alpha"], None);

        let (joined, _) = joining_as(&running, desktop.path(), &live, &typed_code(&dir), host);

        joined.unwrap();
        let hosted = crate::config::hosted_authority(&config).unwrap();
        assert_eq!(hosted, Some(url.clone()), "host {host}");
    }
}

#[test]
fn joining_another_authority_than_the_one_hosted_on_replaces_the_table_and_shares_nothing() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let desktop = TempDir::new().unwrap();
    define_herd(desktop.path(), "alpha");
    let config = desktop.path().join("config.toml");
    std::fs::write(&config, "[authority]\nurl = \"https://other.lan:7443\"\n").unwrap();
    let live = live_in(&["alpha"], None);

    let (joined, _) = joining_as(&running, desktop.path(), &live, &typed_code(&dir), true);

    joined.unwrap();
    let url = format!("https://{}", running.addrs()[0]);
    assert_eq!(crate::config::joined_authority(&config).unwrap(), Some(url));
    assert!(crate::config::shares(&config).unwrap().is_empty());
}

#[test]
fn joining_another_url_empties_shared_naming_its_herds_and_rejoining_the_same_one_keeps_it() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let url = format!("https://{}", running.addrs()[0]);
    let laptop = TempDir::new().unwrap();
    define_herd(laptop.path(), "alpha");
    let config = laptop.path().join("config.toml");
    let shared = "\n[shared]\nalpha = true\n";
    std::fs::write(
        &config,
        format!("authority = \"https://old.lan:7443\"\n{shared}"),
    )
    .unwrap();

    let (joined, said) = joining(&running, laptop.path(), &["alpha"], &typed_code(&dir));

    joined.unwrap();
    assert!(
        said.contains("emptied [shared]") && said.contains("alpha"),
        "{said}"
    );
    assert!(crate::config::shares(&config).unwrap().is_empty());

    crate::config::set_share(&config, "alpha", crate::config::Share::Whole).unwrap();
    log.append("alpha", "laptop-2-adopt-1", json!({})).unwrap();
    trust(dir.path()).revoke("laptop-2").unwrap();
    let (joined, said) = joining(&running, laptop.path(), &["alpha"], &typed_code(&dir));
    joined.unwrap();
    assert!(!said.contains("emptied"), "{said}");
    assert_eq!(crate::config::shares(&config).unwrap().len(), 1);
    assert_eq!(crate::config::joined_authority(&config).unwrap(), Some(url));
}

/// Joins `url`, whose address must be 127.0.0.1:443, which a test can't listen
/// on: `running` answers there instead.
fn joining_on_443(
    running: &Running,
    config_dir: &Path,
    url: &str,
    live: &[&str],
    typed: &str,
) -> (anyhow::Result<()>, String) {
    let pin = super::hex(&running.fingerprint());
    let serving = running.addrs()[0];
    let reach = |url: &str| {
        let address = Address::of_url(url)?;
        assert_eq!(address.sockets(), ["127.0.0.1:443".parse().unwrap()]);
        Ok(address.connecting_to(serving))
    };
    let mut out = Vec::new();
    let joined = join::join_reaching(
        &join::Join {
            url,
            device: Some("laptop-2"),
            config_dir,
            state: config_dir,
            members: &live_in(live, Some("laptop-2")),
            members_now: &|| Ok(live_in(live, Some("laptop-2"))),
            follow: &[],
            host: false,
            pin: Some(&pin),
        },
        &reach,
        &mut typed.as_bytes(),
        &mut out,
    );
    (joined, String::from_utf8(out).unwrap())
}

#[test]
fn joining_with_no_port_connects_to_443_and_keeps_the_address_with_it() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    for url in ["https://127.0.0.1", "https://127.0.0.1/"] {
        let laptop = TempDir::new().unwrap();
        let _ = trust(dir.path()).revoke("laptop-2");

        let (joined, said) = joining_on_443(&running, laptop.path(), url, &[], &typed_code(&dir));

        joined.unwrap();
        assert!(
            said.contains("joined https://127.0.0.1:443 as laptop-2"),
            "{said}"
        );
        let read = |file: &str| std::fs::read_to_string(laptop.path().join(file)).unwrap();
        assert_eq!(
            read("config.toml"),
            "authority = \"https://127.0.0.1:443\"\nhost = \"laptop-2\"\n"
        );
        for file in ["authority/client.json", "authority/private/token.json"] {
            let kept: Value = serde_json::from_str(&read(file)).unwrap();
            assert_eq!(kept["url"], "https://127.0.0.1:443", "{file}");
        }
    }
}

#[test]
fn a_machine_joined_with_port_443_goes_on_as_it_was_and_joins_again_without_the_port() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    // Followed there, with a member here: joining another authority would refuse.
    log.append("beta", "tower-adopt-1", json!({})).unwrap();
    let laptop = TempDir::new().unwrap();
    let with_port = "https://127.0.0.1:443";
    let (joined, _) = joining_on_443(&running, laptop.path(), with_port, &[], &typed_code(&dir));
    joined.unwrap();
    define_herd(laptop.path(), "alpha");
    let config = laptop.path().join("config.toml");
    let before = "authority = \"https://127.0.0.1:443\"\nhost = \"laptop-2\"\n\n\
                  [shared]\nalpha = true\n";
    std::fs::write(&config, before).unwrap();
    let client_json = laptop.path().join("authority/client.json");
    let paired = std::fs::read_to_string(&client_json).unwrap();
    // What `herd share`, `loopherd host` and `watch` go by.
    let goes_on = || {
        let pairing = super::joined(laptop.path()).unwrap();
        assert_eq!(pairing.url, with_port);
        for authority in [
            crate::config::joined_authority(&config).unwrap(),
            crate::config::publishing_authority(&config).unwrap(),
            super::paired_url(laptop.path()),
        ] {
            assert_eq!(authority.as_deref(), Some(with_port));
        }
        let sharing = crate::share::Sharing {
            config_dir: laptop.path().to_path_buf(),
            state: laptop.path().to_path_buf(),
            url: pairing.url,
            key: pairing.key,
            device: pairing.device,
            hosted: None,
            serving: None,
        };
        assert!(sharing.now().unwrap().contains_key("alpha"));
    };
    goes_on();

    for again in ["https://127.0.0.1", with_port] {
        trust(dir.path()).revoke("laptop-2").unwrap();
        let live = ["alpha", "beta"];
        let (joined, said) =
            joining_on_443(&running, laptop.path(), again, &live, &typed_code(&dir));

        joined.unwrap();
        assert!(!said.contains("emptied"), "{again}: {said}");
        assert!(!said.contains("replaces"), "{again}: {said}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before, "{again}");
        assert_eq!(std::fs::read_to_string(&client_json).unwrap(), paired);
        goes_on();
    }

    // Written by hand with no port, it is the same authority still.
    std::fs::write(&config, before.replace(":443", "")).unwrap();
    goes_on();
}

#[test]
fn a_join_that_cant_connect_says_443_was_assumed_only_when_no_port_was_given() {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let nobody = closed.local_addr().unwrap();
    drop(closed);
    let hint = "no port was given, so 443 was tried; if the authority listens on another, \
                name it: https://127.0.0.1:<port>";
    for (url, hinted) in [
        ("https://127.0.0.1", true),
        ("https://127.0.0.1:443", false),
    ] {
        let laptop = TempDir::new().unwrap();
        let joined = join::join_reaching(
            &join::Join {
                url,
                device: Some("laptop-2"),
                config_dir: laptop.path(),
                state: laptop.path(),
                members: &BTreeMap::new(),
                members_now: &|| Ok(BTreeMap::new()),
                follow: &[],
                host: false,
                pin: None,
            },
            &|url| Ok(Address::of_url(url)?.connecting_to(nobody)),
            &mut "".as_bytes(),
            &mut Vec::new(),
        );

        let said = format!("{:#}", joined.unwrap_err());
        let failed = "pair with the authority at https://127.0.0.1:443: \
                      the authority is unreachable: ";
        assert!(said.starts_with(failed), "{said}");
        assert_eq!(said.ends_with(hint), hinted, "{said}");
        assert_eq!(said.contains("no port"), hinted, "{said}");
    }
}

#[test]
fn a_join_given_no_port_whose_authority_answers_with_another_certificate_says_nothing_of_443() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let serving = running.addrs()[0];
    let laptop = TempDir::new().unwrap();
    let joined = join::join_reaching(
        &join::Join {
            url: "https://127.0.0.1",
            device: Some("laptop-2"),
            config_dir: laptop.path(),
            state: laptop.path(),
            members: &BTreeMap::new(),
            members_now: &|| Ok(BTreeMap::new()),
            follow: &[],
            host: false,
            pin: Some(&"00".repeat(32)),
        },
        &|url| Ok(Address::of_url(url)?.connecting_to(serving)),
        &mut "".as_bytes(),
        &mut Vec::new(),
    );

    let said = format!("{:#}", joined.unwrap_err());
    assert!(said.contains("isn't the one --pin names"), "{said}");
    assert!(!said.contains("no port was given"), "{said}");
}

#[test]
fn a_shared_herd_clashes_with_one_of_that_name_on_another_url() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "tower-adopt-1", json!({})).unwrap();
    let laptop = TempDir::new().unwrap();
    define_herd(laptop.path(), "alpha");
    let config = laptop.path().join("config.toml");
    let before = "authority = \"https://old.lan:7443\"\n\n[shared]\nalpha = true\n";
    std::fs::write(&config, before).unwrap();

    let (joined, _) = joining(&running, laptop.path(), &[], &typed_code(&dir));

    let refusal = format!("{:#}", joined.unwrap_err());
    assert!(
        refusal.contains("has a herd alpha, and so does this machine"),
        "{refusal}"
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
}

#[test]
fn a_rejoin_under_another_device_refuses_naming_the_members_that_carry_the_old_one() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let carried = live_in(&["alpha", "beta"], Some("laptop"));
    let labelled = |laptop: &Path| {
        std::fs::write(laptop.join("config.toml"), "host = \"laptop\"\n").unwrap();
    };
    let paired = |laptop: &Path| {
        std::fs::create_dir_all(laptop.join("authority")).unwrap();
        let client = r#"{"url": "https://desk.lan:7443", "device": "laptop", "token": "t"}"#;
        std::fs::write(laptop.join("authority/client.json"), client).unwrap();
    };
    type Setup<'a> = &'a dyn Fn(&Path);
    let cases: [(Setup, bool); 2] = [(&labelled, false), (&paired, true)];
    for (setup, host) in cases {
        let laptop = TempDir::new().unwrap();
        setup(laptop.path());
        let before = std::fs::read_dir(laptop.path()).unwrap().count();

        let (joined, said) = joining_as(&running, laptop.path(), &carried, "", host);

        let refusal = format!("{:#}", joined.unwrap_err());
        assert_eq!(
            refusal,
            "joining as laptop-2 would leave this machine's unretired members on laptop \
             looking hosted elsewhere: alpha-1, beta-1; retire them, or join with --device laptop",
            "host {host}"
        );
        assert_eq!(said, "");
        assert_eq!(std::fs::read_dir(laptop.path()).unwrap().count(), before);
    }
}

#[test]
fn rejoining_as_the_herds_host_leaves_its_laptops_members_alone() {
    let dir = TempDir::new().unwrap();
    let desktop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    std::fs::write(desktop.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let laptops = live_in(&["alpha"], Some("laptop"));

    let (joined, _) = joining_as(
        &running,
        desktop.path(),
        &laptops,
        &format!("{code}\n"),
        true,
    );

    joined.unwrap();
}

#[test]
fn joining_as_a_host_does_what_a_plain_join_does_and_prints_how_to_share() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let live = live_in(&["alpha"], None);
    let mut configs = vec![];
    for host in [false, true] {
        let desktop = TempDir::new().unwrap();
        let _ = trust(dir.path()).revoke("laptop-2");
        let (joined, said) = joining_as(&running, desktop.path(), &live, &typed_code(&dir), host);
        joined.unwrap();
        assert_eq!(said.contains("loopherd herd share <herd>"), host, "{said}");
        assert_eq!(super::joined(desktop.path()).unwrap().device, "laptop-2");
        configs.push(std::fs::read_to_string(desktop.path().join("config.toml")).unwrap());
    }
    let url = format!("https://{}", running.addrs()[0]);
    assert_eq!(
        configs[0],
        format!("authority = \"{url}\"\nhost = \"laptop-2\"\n")
    );
    assert_eq!(configs[0], configs[1]);
}

/// Whom the host configured in `dir` takes the keeper `bob` for.
fn keeper_bob(dir: &TempDir) -> Keeper {
    Roster::read(dir.path()).unwrap().keeper(Some("bob"))
}

#[test]
fn pairing_again_forgets_the_people_read_through_the_earlier_pairing() {
    let dir = TempDir::new().unwrap();
    let desktop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let host = || {
        let code = trust(dir.path())
            .issue(SystemTime::now(), None)
            .unwrap()
            .code;
        let (joined, _) = joining_as(
            &running,
            desktop.path(),
            &BTreeMap::new(),
            &format!("{code}\n"),
            true,
        );
        joined.unwrap();
        let config = desktop.path().join("config.toml");
        crate::config::set_share(&config, "alpha", crate::config::Share::Whole).unwrap();
    };
    trust(dir.path())
        .issue(SystemTime::now(), Some("bob"))
        .unwrap();
    host();
    assert_eq!(keeper_bob(&desktop), Keeper::Elsewhere("bob".into()));
    trust(dir.path()).revoke("laptop-2").unwrap();
    assert_eq!(keeper_bob(&desktop), Keeper::Elsewhere("bob".into()));

    host();
    drop(running);

    assert_eq!(keeper_bob(&desktop), Keeper::Unknown("bob".into()));
}

#[test]
fn a_host_on_an_authority_without_a_people_list_resolves_keepers_from_its_own_people() {
    let dir = TempDir::new().unwrap();
    let host = TempDir::new().unwrap();
    let body = json!({"code": "not_found", "message": "no such path"});
    let (pin, url) = refusing_at(dir.path(), "404 Not Found", body);
    trust(host.path())
        .issue(SystemTime::now(), Some("bob"))
        .unwrap();
    host_on(&host, pin, &url);

    assert_eq!(keeper_bob(&host), Keeper::Elsewhere("bob".into()));
}

/// Pairs the machine configured in `host` with the authority at `url`, to host its herds on.
fn host_on(host: &TempDir, pin: [u8; 32], url: &str) {
    let client = json!({"url": url, "device": "desk", "token": TOKEN, "pin": super::hex(&pin)});
    let authority = host.path().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    std::fs::write(authority.join("client.json"), client.to_string()).unwrap();
    crate::config::set_hosted_authority(&host.path().join("config.toml"), url).unwrap();
}

#[test]
fn a_people_list_of_the_wrong_shape_leaves_the_kept_one_or_the_hosts_own_people() {
    let malformed = [
        json!([]),
        json!(["https://elsewhere", [], null]),
        json!("x"),
        json!(3),
        json!(null),
        json!({}),
        json!({"people": null}),
        json!({"people": {"id": "p-bob"}}),
        json!({"people": ["bob"]}),
        json!({"people": [["bob"]]}),
        json!({"people": [{"name": "bob"}]}),
        json!({"people": [{"id": 3, "name": "bob", "role": "owner"}]}),
        json!({"people": [], "you": 3}),
    ];
    for body in malformed {
        for kept in [true, false] {
            let dir = TempDir::new().unwrap();
            let host = TempDir::new().unwrap();
            let (pin, url) = refusing_at(dir.path(), "200 OK", body.clone());
            host_on(&host, pin, &url);
            if kept {
                let bob = json!({"id": "p-bob", "name": "bob", "role": "operator"});
                let list = json!({"url": url, "people": [bob], "you": null});
                std::fs::write(host.path().join("authority/people.json"), list.to_string())
                    .unwrap();
            }

            let expected = match kept {
                true => Keeper::Elsewhere("bob".into()),
                false => Keeper::Unknown("bob".into()),
            };
            assert_eq!(keeper_bob(&host), expected, "{body}, kept: {kept}");
        }
    }
}

#[test]
fn join_with_a_wrong_code_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let laptop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    trust(dir.path()).issue(SystemTime::now(), None).unwrap();
    let (joined, _) = joining(&running, laptop.path(), &[], "0000-0000-0000-0000\n");
    let refusal = format!("{:#}", joined.unwrap_err());
    assert!(refusal.contains("bad_pairing_code"), "{refusal}");
    assert!(!laptop.path().join("authority/client.json").exists());
    assert!(!laptop.path().join("config.toml").exists());
}

#[test]
fn joining_another_authority_says_which_it_replaces() {
    let dir = TempDir::new().unwrap();
    let laptop = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let old = "https://old.lan:7443";
    std::fs::write(
        laptop.path().join("config.toml"),
        format!("authority = \"{old}\"\n"),
    )
    .unwrap();
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let (joined, said) = joining(&running, laptop.path(), &[], &format!("{code}\n"));
    joined.unwrap();
    assert!(said.contains(&format!("joined to {old}")), "{said}");
}

#[test]
fn a_code_typed_after_the_servers_request_timeout_still_pairs() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(bodies));
    let running = serve_with_request_timeout(dir.path(), log, TOKEN, Duration::from_millis(200));
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let pairing = Pairing::connect(running.addrs()[0].into(), Some(running.fingerprint())).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let token = pairing.pair(&code, "phone").unwrap();
    assert!(client(&running, &token).herds().is_ok());
}

/// Starts a pairing `POST`, drips its body as `split` cuts it, and expects the authority to hang up partway with the code unspent.
fn assert_slow_pairing_body_is_dropped(
    split: fn(&mut rustls::ClientConnection, &str) -> Vec<Vec<u8>>,
) {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(bodies));
    let timeout = Duration::from_millis(500);
    let running = serve_with_request_timeout(dir.path(), log, TOKEN, timeout);
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;
    let body = json!({ "code": code, "device": "a-slow-phone-with-a-long-name" }).to_string();
    let mut stream = client(&running, TOKEN).tls_stream().unwrap();
    let head = format!(
        "POST /v1/pair HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.flush().unwrap();
    let chunks = split(&mut stream.conn, &body);
    let (_last, unfinished) = chunks.split_last().unwrap();
    assert!(
        hung_up_during_drip(&mut stream.sock, unfinished, timeout / 10),
        "still reading after {} chunks",
        unfinished.len()
    );
    assert!(pair(&running, &code, "phone").is_ok());
}

/// Sends one chunk per `gap`; whether the other end closed the connection meanwhile.
fn hung_up_during_drip(tcp: &mut TcpStream, chunks: &[Vec<u8>], gap: Duration) -> bool {
    tcp.set_read_timeout(Some(gap)).unwrap();
    chunks.iter().any(|chunk| {
        if tcp.write_all(chunk).is_err() {
            return true;
        }
        let mut heard = [0; 4096];
        loop {
            match tcp.read(&mut heard) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(e) => {
                    return !matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    );
                }
            }
        }
    })
}

fn tls_records(conn: &mut rustls::ClientConnection, plaintext: &[u8]) -> Vec<u8> {
    conn.writer().write_all(plaintext).unwrap();
    let mut wire = Vec::new();
    while conn.wants_write() {
        conn.write_tls(&mut wire).unwrap();
    }
    wire
}

#[test]
fn a_pairing_body_sent_a_byte_at_a_time_is_dropped_at_the_request_deadline() {
    assert_slow_pairing_body_is_dropped(|conn, body| {
        body.bytes()
            .map(|byte| tls_records(conn, &[byte]))
            .collect()
    });
}

#[test]
fn a_pairing_body_in_one_slow_tls_record_is_dropped_at_the_request_deadline() {
    assert_slow_pairing_body_is_dropped(|conn, body| {
        tls_records(conn, body.as_bytes())
            .into_iter()
            .map(|byte| vec![byte])
            .collect()
    });
}

#[test]
fn a_log_socket_takes_a_write_and_echoes_it_after_the_request_deadline() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(bodies));
    log.append("alpha", "a1", json!(1)).unwrap();
    let timeout = Duration::from_millis(500);
    let running = serve_with_request_timeout(dir.path(), log, TOKEN, timeout);
    let mut socket = caught_up_socket(&running);
    std::thread::sleep(timeout);

    let write = json!({"type": "write", "write_id": "w1", "body": 2});
    let ack = frame_after(&mut socket, write);
    let echo: Value = serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();

    assert_eq!(
        [ack, echo],
        [
            json!({"type": "ack", "write_id": "w1", "seq": 2, "duplicate": false}),
            json!({"type": "event", "seq": 2, "write_id": "w1", "body": 2}),
        ]
    );
}

#[test]
fn an_open_socket_closes_when_the_devices_file_cannot_be_read() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "a1", json!(1)).unwrap();
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    let follow = json!({"type": "follow", "cursor": 0}).to_string();
    socket.send(tungstenite::Message::text(follow)).unwrap();
    while !socket.read().unwrap().to_string().contains("caught_up") {}
    let tcp = &socket.get_ref().sock;
    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    std::fs::write(dir.path().join("authority/devices.json"), "{ not json").unwrap();
    let broke = Instant::now();
    let close = loop {
        match socket.read().unwrap() {
            tungstenite::Message::Close(frame) => break frame,
            _ => continue,
        }
    };
    assert_eq!(close.map(|frame| u16::from(frame.code)), Some(1011));
    assert!(broke.elapsed() < Duration::from_secs(2));
}

fn devices_json(dir: &Path) -> Value {
    let text = std::fs::read_to_string(dir.join("authority/devices.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn pairing_for_a_named_person_creates_them_and_their_device_carries_their_id() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let issued = trust(dir.path())
        .issue(SystemTime::now(), Some("alice"))
        .unwrap();
    assert_eq!(issued.person.name, "alice");
    assert_eq!(issued.person.role, Role::Operator);
    pair(&running, &issued.code, "phone").unwrap();
    let again = trust(dir.path())
        .issue(SystemTime::now(), Some("alice"))
        .unwrap();
    assert_eq!(again.person.id, issued.person.id);
    pair(&running, &again.code, "tablet").unwrap();

    let stored = devices_json(dir.path());
    let carried: Vec<&Value> = stored["devices"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["name"] == "phone" || d["name"] == "tablet")
        .map(|d| &d["person"])
        .collect();
    assert_eq!(
        carried,
        [&json!(issued.person.id), &json!(issued.person.id)]
    );
}

#[test]
fn pairing_with_no_person_picks_the_owner_person() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let trust = trust(dir.path());
    let owner = trust.issue(SystemTime::now(), None).unwrap();
    assert_eq!(owner.person.role, Role::Owner);
    pair(&running, &owner.code, "phone").unwrap();
    trust.issue(SystemTime::now(), Some("bob")).unwrap();
    let again = trust.issue(SystemTime::now(), None).unwrap();
    assert_eq!(again.person.id, owner.person.id);
}

#[test]
fn a_person_name_outside_the_rules_is_refused() {
    let dir = TempDir::new().unwrap();
    let refused = trust(dir.path()).issue(SystemTime::now(), Some("al ice"));
    assert!(refused.is_err());
}

#[test]
fn serving_moves_devices_without_a_person_to_one_owner_person_once() {
    let dir = TempDir::new().unwrap();
    write_devices(
        dir.path(),
        &[("laptop", TOKEN), ("phone", "tok-phone-0123456789")],
    );
    drop(start_on(dir.path()));
    let first = paired_elsewhere(devices_json(dir.path()));
    let people = first["people"].as_array().unwrap();
    assert_eq!(people.len(), 1, "{first}");
    assert_eq!(people[0]["name"], super::trust::default_person_name());
    assert_eq!(people[0]["role"], "owner");
    let owner = &people[0]["id"];
    let carried: Vec<&Value> = first["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| &d["person"])
        .collect();
    assert_eq!(carried, [owner, owner]);

    drop(start_on(dir.path()));
    assert_eq!(paired_elsewhere(devices_json(dir.path())), first);
}

/// `devices` without the serving machine's own device, which each start pairs anew.
fn paired_elsewhere(mut devices: Value) -> Value {
    if let Some(list) = devices["devices"].as_array_mut() {
        list.retain(|d| d["local"] != true);
    }
    devices
}

fn start_on(dir: &Path) -> Running {
    start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: dir.join("authority"),
        log: Arc::new(InProcessLog::new(bodies)),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap()
}

fn paired(running: &Running, dir: &Path, person: Option<&str>, device: &str) -> String {
    let issued = trust(dir).issue(SystemTime::now(), person).unwrap();
    pair(running, &issued.code, device).unwrap()
}

fn person<'a>(people: &'a [PersonView], name: &str) -> &'a PersonView {
    people
        .iter()
        .find(|p| p.person.name == name)
        .unwrap_or_else(|| panic!("no {name}"))
}

#[test]
fn a_revoked_device_stays_on_record_and_its_name_can_pair_again() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let old = paired(&running, dir.path(), Some("alice"), "phone");
    assert!(trust(dir.path()).revoke("phone").unwrap());
    assert!(!trust(dir.path()).revoke("phone").unwrap());
    let stored = devices_json(dir.path());
    let phone = stored["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "phone")
        .unwrap();
    assert!(
        phone["revoked_at"].as_str().unwrap().starts_with("20"),
        "{phone}"
    );
    assert!(trust(dir.path()).authorize(&old).unwrap().is_none());
    assert!(
        trust(dir.path())
            .devices()
            .unwrap()
            .iter()
            .all(|d| d.name != "phone")
    );
    let new = paired(&running, dir.path(), Some("alice"), "phone");
    assert!(trust(dir.path()).authorize(&new).unwrap().is_some());
}

#[test]
fn people_lists_each_person_with_their_paired_devices() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    paired(&running, dir.path(), Some("alice"), "phone");
    paired(&running, dir.path(), Some("alice"), "tablet");
    trust(dir.path()).revoke("tablet").unwrap();
    let people = trust(dir.path()).people().unwrap();
    let alice = person(&people, "alice");
    assert_eq!(alice.person.role, Role::Operator);
    assert_eq!(alice.devices, ["phone"]);
    let owner = person(&people, &super::trust::default_person_name());
    assert_eq!(owner.person.role, Role::Owner);
    let own = super::host_label(Some(dir.path())).unwrap();
    assert_eq!(owner.devices, ["laptop".to_string(), own]);
}

#[test]
fn people_set_changes_a_role_and_links_or_unlinks_a_github_login() {
    let dir = TempDir::new().unwrap();
    let trust = trust(dir.path());
    trust.issue(SystemTime::now(), Some("alice")).unwrap();
    let alice = trust
        .set_person("alice", Some(Role::Owner), Some("alice-gh"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (alice.role, alice.github.as_deref()),
        (Role::Owner, Some("alice-gh"))
    );
    let alice = trust.set_person("alice", None, Some("")).unwrap().unwrap();
    assert_eq!((alice.role, alice.github), (Role::Owner, None));
    assert_eq!(
        trust.set_person("carol", Some(Role::Owner), None).unwrap(),
        Err(PeopleRefused::NoSuchPerson("carol".into()))
    );
    assert_eq!(
        trust
            .set_person("alice", None, Some("not a login"))
            .unwrap(),
        Err(PeopleRefused::BadGithubLogin("not a login".into()))
    );
}

#[test]
fn the_last_owner_cannot_become_an_operator() {
    let dir = TempDir::new().unwrap();
    let trust = trust(dir.path());
    let owner = trust.issue(SystemTime::now(), None).unwrap().person;
    assert_eq!(
        trust
            .set_person(&owner.name, Some(Role::Operator), None)
            .unwrap(),
        Err(PeopleRefused::LastOwner(owner.name.clone()))
    );
    trust.issue(SystemTime::now(), Some("alice")).unwrap();
    trust
        .set_person("alice", Some(Role::Owner), None)
        .unwrap()
        .unwrap();
    assert!(
        trust
            .set_person(&owner.name, Some(Role::Operator), None)
            .unwrap()
            .is_ok()
    );
}

#[test]
fn removing_a_person_revokes_every_device_of_theirs_and_keeps_their_name() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let phone = paired(&running, dir.path(), Some("alice"), "phone");
    let tablet = paired(&running, dir.path(), Some("alice"), "tablet");
    let id = person(&trust(dir.path()).people().unwrap(), "alice")
        .person
        .id
        .clone();
    let revoked = trust(dir.path())
        .remove_person("alice", &[])
        .unwrap()
        .unwrap();
    assert_eq!(revoked, ["phone", "tablet"]);
    for token in [&phone, &tablet] {
        assert!(trust(dir.path()).authorize(token).unwrap().is_none());
    }
    let people = trust(dir.path()).people().unwrap();
    let alice = person(&people, "alice");
    assert_eq!(alice.person.id, id);
    assert!(alice.person.removed_at.is_some());
    assert!(alice.devices.is_empty());
    assert_eq!(
        trust(dir.path()).remove_person("alice", &[]).unwrap(),
        Err(PeopleRefused::Removed("alice".into()))
    );
}

#[test]
fn pairing_a_new_device_brings_a_removed_person_back() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    paired(&running, dir.path(), Some("alice"), "phone");
    trust(dir.path())
        .remove_person("alice", &[])
        .unwrap()
        .unwrap();
    paired(&running, dir.path(), Some("alice"), "phone");
    let people = trust(dir.path()).people().unwrap();
    let alice = person(&people, "alice");
    assert_eq!(alice.person.removed_at, None);
    assert_eq!(alice.devices, ["phone"]);
}

#[test]
fn removing_the_last_owner_or_a_keeper_is_refused_naming_the_herds() {
    let dir = TempDir::new().unwrap();
    let trust = trust(dir.path());
    let owner = trust.issue(SystemTime::now(), None).unwrap().person;
    trust.issue(SystemTime::now(), Some("alice")).unwrap();
    assert_eq!(
        trust.remove_person(&owner.name, &[]).unwrap(),
        Err(PeopleRefused::LastOwner(owner.name.clone()))
    );
    let keepers = [
        ("alpha".to_string(), "alice".to_string()),
        ("beta".to_string(), owner.name.clone()),
        ("gamma".to_string(), "alice".to_string()),
    ];
    assert_eq!(
        trust.remove_person("alice", &keepers).unwrap(),
        Err(PeopleRefused::Keeper(
            "alice".into(),
            vec!["alpha".into(), "gamma".into()]
        ))
    );
    let people = trust.people().unwrap();
    assert_eq!(person(&people, "alice").person.removed_at, None);
}

#[test]
fn a_persons_name_in_another_case_picks_them_and_never_makes_a_second_person() {
    let dir = TempDir::new().unwrap();
    let trust = trust(dir.path());
    let alice = trust
        .issue(SystemTime::now(), Some("alice"))
        .unwrap()
        .person;

    let again = trust
        .issue(SystemTime::now(), Some("Alice"))
        .unwrap()
        .person;
    assert_eq!(again, alice);
    let set = trust.set_person("ALICE", None, Some("alice-gh")).unwrap();
    assert_eq!(set.unwrap().id, alice.id);
    let keepers = [("alpha".to_string(), "Alice".to_string())];
    assert_eq!(
        trust.remove_person("alice", &keepers).unwrap(),
        Err(PeopleRefused::Keeper("alice".into(), vec!["alpha".into()]))
    );
    assert!(trust.remove_person("aLICE", &[]).unwrap().is_ok());
}

#[test]
fn two_people_whose_names_already_differ_only_by_case_are_each_picked_by_their_exact_name() {
    let dir = TempDir::new().unwrap();
    let people = json!([
        {"id": "p-0", "name": "dana", "role": "owner"},
        {"id": "p-1", "name": "Alice", "role": "operator"},
        {"id": "p-2", "name": "alice", "role": "operator"},
    ]);
    write_store(dir.path(), &json!({"people": people, "devices": []}));
    let trust = trust(dir.path());

    let picked = trust.issue(SystemTime::now(), Some("alice")).unwrap();
    assert_eq!(picked.person.id, "p-2");
    let keepers = [("alpha".to_string(), "Alice".to_string())];
    assert!(trust.remove_person("alice", &keepers).unwrap().is_ok());
    assert_eq!(
        trust.remove_person("Alice", &keepers).unwrap(),
        Err(PeopleRefused::Keeper("Alice".into(), vec!["alpha".into()]))
    );
}

#[test]
fn a_device_naming_a_person_no_one_is_is_refused_and_one_from_before_people_is_an_owners() {
    let dir = TempDir::new().unwrap();
    let device =
        |name: &str, token: &str| json!({"name": name, "token_sha256": token_sha256(token)});
    let mut unknown = device("phone", "tok-unknown");
    unknown["person"] = json!("p-gone");
    write_store(
        dir.path(),
        &json!({"people": [], "devices": [unknown, device("laptop", "tok-old")]}),
    );
    let trust = trust(dir.path());

    assert_eq!(trust.authorize("tok-unknown").unwrap(), None);
    let old = trust.authorize("tok-old").unwrap().unwrap();
    assert_eq!((old.person, old.role), (None, Role::Owner));
}

#[test]
fn a_code_for_a_person_no_longer_on_record_pairs_no_one() {
    let dir = TempDir::new().unwrap();
    let trust = trust(dir.path());
    let issued = trust.issue(SystemTime::now(), Some("alice")).unwrap();
    write_store(dir.path(), &json!({"people": [], "devices": []}));

    let redeemed = trust.redeem(&issued.code, "phone", false, SystemTime::now());
    assert_eq!(redeemed.unwrap(), Err(super::trust::Refused::BadCode));
}

fn write_store(dir: &Path, store: &Value) {
    let path = dir.join("authority/devices.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, store.to_string()).unwrap();
}

fn request(verb: &str) -> Value {
    json!({"kind": "request", "verb": verb})
}

#[test]
fn an_operator_sends_its_verbs_and_the_host_verbs_and_any_other_verb_is_refused_appending_nothing()
{
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let operator = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "phone"),
    );
    let owner = client(&running, TOKEN);
    log.append("alpha", "w-1", json!({"kind": "note"})).unwrap();
    let host_verbs = [
        "member_set",
        "member_removed",
        "mailbox_append",
        "mark_set",
        "mark_removed",
        "handoff_written",
        "handoff_set_aside",
        "pane_state",
    ];
    let operator_verbs = [
        "tell",
        "feed",
        "pause",
        "resume",
        "mark_read",
        "reserve",
        "herd_get",
        "shepherd_claim",
        "shepherd_reply",
    ];
    for verb in operator_verbs.into_iter().chain(host_verbs) {
        let write_id = format!("op-{verb}");
        assert!(
            operator.append("alpha", &write_id, request(verb)).is_ok(),
            "{verb}"
        );
    }
    for verb in ["stub_shape", "add", "retire"] {
        let write_id = format!("op-{verb}");
        let refused = operator.append("alpha", &write_id, request(verb));
        assert!(
            matches!(&refused, Err(LogError::Transport(m)) if m.starts_with("forbidden")),
            "{verb}: {refused:?}"
        );
    }
    assert_eq!(log.read_after("alpha", 1).unwrap().len(), 17);
    assert!(
        owner
            .append("alpha", "own-stub", request("stub_shape"))
            .is_ok()
    );
}

#[test]
fn an_operator_writes_only_the_event_kinds_its_own_commands_do_and_an_owner_any() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let operator = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "alices-laptop"),
    );
    let owner = client(&running, TOKEN);

    for kind in ["wait.set", "wait.cleared", "reservation.cleared"] {
        let body = json!({"kind": kind, "member": "pr-7"});
        let written = operator.append("alpha", &format!("op-{kind}"), body);
        assert!(written.is_ok(), "{kind}: {written:?}");
    }
    let refused_bodies = [
        json!({"kind": "reservation", "member": "pr-7"}),
        json!({"kind": "a.kind.added.later"}),
        json!({"no": "kind"}),
        json!("text"),
    ];
    for (n, body) in refused_bodies.into_iter().enumerate() {
        let refused = operator.append("alpha", &format!("op-refused-{n}"), body.clone());
        assert!(
            matches!(&refused, Err(LogError::Transport(m)) if m.starts_with("forbidden")),
            "{body}: {refused:?}"
        );
        let written = owner.append("alpha", &format!("own-{n}"), body);
        assert!(written.is_ok(), "{written:?}");
    }
    assert_eq!(log.read_after("alpha", 0).unwrap().len(), 7);
}

#[test]
fn an_operator_clears_a_reservation_only_once_it_is_no_longer_live() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let running = serve_with_token(dir.path(), log.clone(), TOKEN);
    let operator = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "alices-laptop"),
    );
    let reserve = |member: &str, minutes_ago: u64| {
        let at = std::time::SystemTime::now() - Duration::from_secs(minutes_ago * 60);
        let at = humantime::format_rfc3339_seconds(at).to_string();
        let body = json!({
            "kind": "reservation", "member": member, "card": "7", "host": "desk", "at": at,
        });
        let write_id = format!("authority:reservation-{member}");
        log.append("alpha", &write_id, body).unwrap();
    };
    reserve("live", 25);
    reserve("lapsed", 31);
    let ahead = std::time::SystemTime::now() + Duration::from_secs(40 * 60);
    let ahead = json!({
        "kind": "reservation", "member": "ahead", "card": "7", "host": "desk",
        "at": humantime::format_rfc3339_seconds(ahead).to_string(),
    });
    log.append("alpha", "authority:reservation-ahead", ahead)
        .unwrap();

    let state = operator.snapshot("alpha").unwrap().state;
    let clear = |member: &str| {
        let body = crate::herd_state::reservation_cleared(&state, member);
        operator.append("alpha", &format!("op-{member}"), body)
    };
    let (live, lapsed, ahead) = (clear("live"), clear("lapsed"), clear("ahead"));

    let left = &log.snapshot("alpha").unwrap().state["reservations"];
    assert_eq!(left["live"], state["reservations"]["live"]);
    assert_eq!(left["lapsed"], Value::Null);
    assert_eq!(left["ahead"], state["reservations"]["ahead"]);
    assert_forbidden(live);
    assert_forbidden(ahead);
    assert!(lapsed.is_ok(), "{lapsed:?}");
}

fn assert_forbidden(written: Result<Appended, LogError>) {
    assert!(
        matches!(&written, Err(LogError::Transport(m)) if m.starts_with("forbidden")),
        "{written:?}"
    );
}

fn lead_question() -> Value {
    let entry = json!({"at": "2026-12-21T10:00:00Z", "kind": "question", "text": "merge it?"});
    json!({"kind": "mailbox.appended", "member": "lead-alpha", "index": 0, "entry": entry})
}

#[test]
fn an_owners_device_cant_forge_the_state_of_a_herd_the_authority_publishes() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    log.append("alpha", "authority:adopt-1", defined).unwrap();
    let laptop = client(&running, TOKEN);

    assert_forbidden(laptop.append("alpha", "forged-1", lead_question()));
    for id in ["laptop-sync-2", "laptop-pane-2", "laptop-handoff-2"] {
        assert_forbidden(laptop.append("alpha", id, lead_question()));
    }

    assert_eq!(log.read_after("alpha", 0).unwrap().len(), 1);
}

#[test]
fn a_device_that_published_a_herd_cant_once_the_authority_does() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    laptop
        .append("alpha", "laptop-adopt-1", defined.clone())
        .unwrap();
    log.append("alpha", "authority:sync-2", defined).unwrap();

    assert_forbidden(laptop.append("alpha", "laptop-sync-3", lead_question()));
}

#[test]
fn a_host_device_publishes_its_own_herds_state_only_under_its_own_publishing_ids() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);

    assert_forbidden(laptop.append("alpha", "forged-1", lead_question()));
    for id in [
        "desk-adopt-1",
        "laptop-2-sync-1",
        "laptop-done-1",
        "laptop-pane-",
    ] {
        assert_forbidden(laptop.append("alpha", id, lead_question()));
    }
    assert_eq!(log.herds().unwrap(), Vec::<String>::new());

    let published = laptop.append("alpha", "laptop-adopt-1", lead_question());
    assert_eq!(published, Ok(Appended::New(1)));
}

#[test]
fn a_device_cant_plant_state_in_a_herd_the_authority_defines_but_hasnt_published() {
    let dir = TempDir::new().unwrap();
    write_devices(dir.path(), &[("laptop", TOKEN)]);
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(bodies));
    let stores = EmbeddedAuthority::at(dir.path());
    let definition = "repo = \"/r\"\n";
    stores
        .herds()
        .create("alpha", definition, &[], &|| Ok(()))
        .unwrap();
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: dir.path().join("authority"),
        log: log.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(move |herd| stores.herds().defines(herd)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let laptop = client(&running, TOKEN);

    assert_forbidden(laptop.append("alpha", "laptop-adopt-1", lead_question()));

    assert_eq!(log.herds().unwrap(), Vec::<String>::new());
    let elsewhere = laptop.append("beta", "laptop-adopt-1", lead_question());
    assert_eq!(elsewhere, Ok(Appended::New(1)));
}

/// Serves `log` from `dir` on a machine that defines `alpha` and keeps it private.
fn served_with_alpha_private(dir: &Path, log: Arc<dyn HerdLog>) -> Running {
    write_devices(dir, &[("laptop", TOKEN), ("desk-2", "tok-desk-2")]);
    start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: dir.join("authority"),
        log,
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|herd| Ok(herd == "alpha")),
        keeps_private: Box::new(|herd| Ok(herd == "alpha")),
    })
    .unwrap()
}

fn unknown<T>(read: Result<T, LogError>) -> bool {
    matches!(read, Err(LogError::UnknownHerd(_)))
}

#[test]
fn a_private_herd_is_in_no_answer_even_when_its_log_holds_it_and_no_device_takes_its_name() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    for herd in ["alpha", "beta"] {
        log.append(herd, "authority:adopt-1", defined.clone())
            .unwrap();
    }
    let running = served_with_alpha_private(dir.path(), log.clone());
    let laptop = client(&running, TOKEN);

    let listing = laptop.listing().unwrap();
    assert_eq!(listing.herds, ["beta"]);
    assert_eq!(listing.published_by, BTreeMap::new());
    assert!(unknown(laptop.snapshot("alpha")));
    assert!(unknown(laptop.read_after("alpha", 0)));
    assert!(unknown(laptop.follow("alpha", 0).next()));
    let pause = json!({"kind": "request", "verb": "pause"});
    assert!(unknown(laptop.append("alpha", "laptop-1", pause)));
    assert_forbidden(laptop.append("alpha", "laptop-adopt-1", defined));
    assert_eq!(log.read_after("alpha", 0).unwrap().len(), 1);
}

#[test]
fn a_name_refused_for_a_private_case_twin_doesnt_name_it() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(
        crate::serve::JournaledLog::open_unserved(&dir.path().join("log"), crate::herd_state::fold)
            .unwrap()
            .unwrap(),
    );
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    log.append("alpha", "authority:adopt-1", defined.clone())
        .unwrap();
    let running = served_with_alpha_private(dir.path(), log);
    let laptop = client(&running, TOKEN);
    let pause = json!({"kind": "request", "verb": "pause"});
    let answers = format!(
        "{:?}\n{:?}",
        laptop.append("ALPHA", "laptop-1", pause),
        laptop.append("ALPHA", "laptop-adopt-1", defined)
    );
    assert!(!answers.contains("alpha"), "{answers}");
}

#[test]
fn until_the_config_is_read_every_name_gets_the_same_answer_which_quotes_nothing() {
    let dir = TempDir::new().unwrap();
    let desk = crate::authority::EmbeddedAuthority::at(dir.path());
    for herd in ["alpha", "beta"] {
        let herds = crate::authority::Authority::herds(&desk);
        (herds.create(herd, "repo = \"/r\"\n", &[], &|| Ok(()))).unwrap();
    }
    std::fs::write(
        dir.path().join("config.toml"),
        "shared_on = \"serve\"\n[shared]\nbeta = true\n[shepherds]\nsecret-herd = ann\n",
    )
    .unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    for herd in ["alpha", "beta"] {
        log.append(herd, "authority:adopt-1", defined.clone())
            .unwrap();
    }
    write_devices(dir.path(), &[("laptop", TOKEN)]);
    let serving = Arc::new(crate::share::Serving::new(dir.path()));
    let _ = serving.convert(&*log);
    let shown = serving.clone();
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: dir.path().join("authority"),
        log,
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(true)),
        keeps_private: Box::new(move |herd| shown.keeps_private(herd)),
    })
    .unwrap();
    let laptop = client(&running, TOKEN);
    let said = |herd| laptop.snapshot(herd).unwrap_err().to_string();
    assert_eq!(said("alpha"), said("beta"));
    assert_eq!(said("alpha"), said("nosuch"));
    assert!(said("alpha").contains("can't tell yet which herds it shares"));
    let pause = json!({"kind": "request", "verb": "pause"});
    let sent = laptop.append("nosuch", "laptop-1", pause).unwrap_err();
    assert_eq!(sent.code(), "internal", "{sent}");
    let told = format!("{:?}{}{sent}", laptop.herds(), said("alpha"));
    for private in ["alpha", "secret-herd", "config.toml:"] {
        assert!(!told.contains(private), "{told}");
    }
}

#[test]
fn a_herd_a_device_published_before_one_here_took_its_name_stays_that_devices() {
    let dir = TempDir::new().unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    log.append("alpha", "laptop-adopt-1", defined.clone())
        .unwrap();
    let running = served_with_alpha_private(dir.path(), log);
    let laptop = client(&running, TOKEN);

    assert_eq!(laptop.herds().unwrap(), ["alpha"]);
    let paused = json!({"kind": "paused.set", "since": "2026-12-18T11:00:00Z", "reason": null});
    assert!(laptop.append("alpha", "laptop-sync-2", paused).is_ok());

    let removed = json!({"kind": "herd.removed"});
    laptop.append("alpha", "laptop-sync-3", removed).unwrap();
    assert!(laptop.herds().unwrap().is_empty());
    assert_forbidden(laptop.append("alpha", "laptop-adopt-4", defined));
}

#[test]
fn the_listing_says_which_herds_any_device_of_the_asking_person_publishes() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let trust = trust(dir.path());
    let paired = |person: Option<&str>, device: &str| {
        let code = trust.issue(SystemTime::now(), person).unwrap().code;
        client(&running, &pair(&running, &code, device).unwrap())
    };
    let owners = paired(None, "desk-2");
    let (bobs, bobs_other) = (paired(Some("bob"), "bob-1"), paired(Some("bob"), "bob-2"));
    let alices = paired(Some("alice"), "alice-1");
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    log.append("home", "authority:adopt-1", defined.clone())
        .unwrap();
    log.append("bobs", "bob-1-adopt-1", defined).unwrap();

    let said = |asking: &RemoteLog| asking.listing().unwrap().published_by_you;
    let only = |herd: &str| Some(BTreeSet::from([herd.to_string()]));
    assert_eq!(said(&bobs), only("bobs"));
    assert_eq!(said(&bobs_other), only("bobs"), "their other device");
    assert_eq!(said(&alices), Some(BTreeSet::new()));
    assert_eq!(said(&owners), only("home"), "what this machine publishes");

    trust.revoke("bob-1").unwrap();
    let none = Some(BTreeSet::new());
    assert_eq!(
        said(&bobs_other),
        none,
        "a revoked device publishes nothing"
    );
}

#[test]
fn only_a_herds_publisher_writes_its_loop_lines() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    let tower = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "tower"),
    );
    // An owner's, so refused by these IDs and not by its role.
    let desk = client(&running, &paired(&running, dir.path(), None, "desk-2"));
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    laptop.append("alpha", "laptop-adopt-1", defined).unwrap();
    let out = json!({
        "kind": "loop.state", "line": "out_of_work", "on": true, "newest_member": null, "refused": 0,
    });

    for id in ["tower-sync-2", "laptop-sync-2", "tower-pane-2", "w-2"] {
        assert_forbidden(tower.append("alpha", id, out.clone()));
    }
    for id in ["laptop-sync-2", "w-2"] {
        assert_forbidden(desk.append("alpha", id, out.clone()));
    }
    let published = laptop.append("alpha", "laptop-sync-2", out);
    assert!(matches!(published, Ok(Appended::New(_))), "{published:?}");
    assert_eq!(log.read_after("alpha", 0).unwrap().len(), 2);
}

#[test]
fn a_devices_runner_ids_publish_only_the_kinds_its_runner_writes() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    let pane = json!({"kind": "pane.state", "member": "ann", "state": "idle"});
    let written =
        json!({"kind": "handoff.written", "member": "ann", "written_at": "2026-12-21T10:00:00Z"});
    let set_aside = json!({"kind": "handoff.set_aside", "member": "ann"});

    for id in ["laptop-pane-1", "laptop-handoff-1"] {
        assert_forbidden(laptop.append("alpha", id, lead_question()));
    }
    assert_forbidden(laptop.append("alpha", "laptop-pane-1", written.clone()));
    assert_forbidden(laptop.append("alpha", "laptop-handoff-1", pane.clone()));

    for (id, body) in [
        ("laptop-pane-1", pane),
        ("laptop-handoff-2", written),
        ("laptop-handoff-3", set_aside),
    ] {
        let published = laptop.append("alpha", id, body);
        assert!(matches!(published, Ok(Appended::New(_))), "{published:?}");
    }
}

/// IDs that end as a publisher's do, whichever device they name, if any.
const PUBLISHERS_IDS: [&str; 9] = [
    "evil-sync-1",
    "evil-adopt-1",
    "laptop-sync-9",
    "laptop-adopt-9",
    "desk-sync-1",
    "desk-adopt-1",
    "sync-1",
    "xsync-1",
    "-sync-1",
];

#[test]
fn no_operators_write_makes_a_device_a_herds_publisher() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    laptop.append("alpha", "laptop-adopt-1", defined).unwrap();
    let _follow = hosting(&laptop, "alpha");
    let token = paired(&running, dir.path(), Some("alice"), "desk");
    let operator = client(&running, &token);
    let before = written(&*log, "alpha");

    for id in PUBLISHERS_IDS {
        let sent = operator.append("alpha", id, request("tell"));
        assert_eq!(
            crate::host_loop::requests::last_publisher(&*log, "alpha"),
            Ok(Some(Writer::Device("laptop".into()))),
            "after a tell sent as {id}"
        );
        assert_forbidden(sent);
        let wait = json!({"kind": "wait.cleared", "member": "ann"});
        assert_forbidden(operator.append("alpha", id, wait));
    }
    assert_eq!(written(&*log, "alpha"), before);
}

#[test]
fn no_owners_write_but_its_own_state_goes_under_a_publishers_id() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    laptop
        .append("alpha", "laptop-adopt-1", defined.clone())
        .unwrap();
    let desk = paired(&running, dir.path(), None, "desk");
    let desk = client(&running, &desk);

    for id in PUBLISHERS_IDS {
        for body in [
            request("add"),
            json!({"kind": "request.done", "request": 1}),
            json!({"kind": "a.kind.added.later"}),
            json!({"no": "kind"}),
            json!("text"),
        ] {
            assert_forbidden(desk.append("alpha", id, body));
        }
        if !id.starts_with("desk-") {
            assert_forbidden(desk.append("alpha", id, defined.clone()));
        }
    }
    assert_eq!(written(&*log, "alpha"), 1);
}

#[test]
fn a_second_owners_device_takes_a_herd_over_by_publishing_its_state() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let desk = paired(&running, dir.path(), None, "desk");
    let (laptop, desk) = (client(&running, TOKEN), client(&running, &desk));
    let publisher = || {
        crate::host_loop::requests::last_publisher(&*log, "alpha")
            .unwrap()
            .unwrap()
    };
    let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    let paused = json!({"kind": "paused.set", "since": "T1", "reason": null});

    laptop.append("alpha", "laptop-adopt-1", defined).unwrap();
    laptop
        .append("alpha", "laptop-sync-2", paused.clone())
        .unwrap();
    assert_eq!(publisher(), Writer::Device("laptop".into()));

    desk.append("alpha", "desk-sync-3", paused).unwrap();
    assert_eq!(publisher(), Writer::Device("desk".into()));
}

#[test]
fn a_device_named_like_a_publishing_id_keeps_every_id_its_clients_make() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let token = paired(&running, dir.path(), None, "my-sync");
    let device = client(&running, &token);
    let mut made = crate::host_loop::requests::WriteIds::new("my-sync");

    // A client's random part is hex, so it may be all digits.
    for id in [made.next_id(), "my-sync-12345678-0001".into()] {
        let sent = device.append(
            "alpha",
            &id,
            json!({"kind": "wait.cleared", "member": "ann"}),
        );
        assert!(sent.is_ok(), "{id}: {sent:?}");
    }
    for name in [
        "done",
        "reservation",
        "shepherd-claimed",
        "shepherd-replied",
        "pane",
        "handoff",
    ] {
        let id = Writer::Device("my-sync".into()).id(&format!("{name}-4"));
        let body = match name {
            "pane" => json!({"kind": "pane.state", "member": "ann", "state": "idle"}),
            "handoff" => json!({"kind": "handoff.set_aside", "member": "ann"}),
            _ => json!({"kind": "request.done", "request": 1}),
        };
        let sent = device.append("alpha", &id, body);
        assert!(sent.is_ok(), "{id}: {sent:?}");
    }
    let state = json!({"kind": "herd.removed"});
    let published = device.append("alpha", "my-sync-sync-9", state);
    assert!(published.is_ok(), "{published:?}");
}

#[test]
fn a_write_of_any_kind_sent_right_after_its_device_is_revoked_is_refused() {
    for body in [
        request("tell"),
        request("shepherd_claim"),
        request("shepherd_reply"),
        request("shepherd_tell"),
        json!({"kind": "shepherd.message"}),
        json!({"kind": "note"}),
    ] {
        assert_refused_once_revoked(body);
    }
}

fn assert_refused_once_revoked(body: Value) {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    assert!(trust(dir.path()).revoke("laptop").unwrap());
    let write = json!({"type": "write", "write_id": "w1", "body": body});
    let _ = socket.send(tungstenite::Message::text(write.to_string()));
    let close = loop {
        match socket.read() {
            Ok(tungstenite::Message::Close(frame)) => break frame,
            Ok(_) => continue,
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(close.map(|frame| u16::from(frame.code)), Some(4401));
    assert!(log.read_after("alpha", 0).is_err());
}

#[test]
fn a_code_issued_before_a_person_is_removed_no_longer_pairs_and_they_stay_removed() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let stale = trust(dir.path())
        .issue(SystemTime::now(), Some("alice"))
        .unwrap();
    trust(dir.path())
        .remove_person("alice", &[])
        .unwrap()
        .unwrap();
    assert_eq!(
        refused_with(pair(&running, &stale.code, "phone")),
        "bad_pairing_code"
    );
    let people = trust(dir.path()).people().unwrap();
    assert!(person(&people, "alice").person.removed_at.is_some());
}

#[test]
fn removing_a_person_leaves_a_code_for_someone_else_good() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    trust(dir.path())
        .issue(SystemTime::now(), Some("alice"))
        .unwrap();
    let bob = trust(dir.path())
        .issue(SystemTime::now(), Some("bob"))
        .unwrap();
    trust(dir.path())
        .remove_person("alice", &[])
        .unwrap()
        .unwrap();
    assert!(pair(&running, &bob.code, "phone").is_ok());
}

/// The events a follower hands out until it has caught up through `head`.
fn followed_through(follower: &mut Follower, head: u64) -> Vec<u64> {
    let mut seqs = vec![];
    loop {
        match follower.next().unwrap() {
            Followed::Event(event) => seqs.push(event.seq),
            Followed::CaughtUp(cursor) if cursor >= head => return seqs,
            Followed::CaughtUp(_) => {}
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_follower_whose_socket_drops_resumes_from_its_cursor_missing_and_repeating_nothing() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    for n in 1..=3 {
        log.append("alpha", &format!("w-{n}"), json!(n)).unwrap();
    }
    let mut follower = client(&running, TOKEN).follow("alpha", 0);
    let mut seqs = vec![];
    for _ in 0..2 {
        match follower.next().unwrap() {
            Followed::Event(event) => seqs.push(event.seq),
            other => panic!("{other:?}"),
        }
    }

    follower.drop_connection();
    for n in 4..=5 {
        log.append("alpha", &format!("w-{n}"), json!(n)).unwrap();
    }
    seqs.extend(followed_through(&mut follower, 5));

    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    assert_eq!(follower.cursor(), 5);
}

#[test]
fn a_follower_hears_events_appended_after_it_caught_up() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "w-1", json!(1)).unwrap();
    let mut follower = client(&running, TOKEN).follow("alpha", 1);
    assert_eq!(followed_through(&mut follower, 1), Vec::<u64>::new());

    log.append("alpha", "w-2", json!(2)).unwrap();
    match follower.next().unwrap() {
        Followed::Event(event) => assert_eq!((event.seq, event.body), (2, json!(2))),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_follower_hands_back_a_cursor_the_log_refuses_without_retrying() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "w-1", json!(1)).unwrap();
    let refused = client(&running, TOKEN).follow("alpha", 7).next();
    assert_eq!(
        refused.unwrap_err(),
        LogError::CursorAhead { cursor: 7, head: 1 }
    );
}

#[test]
fn a_follower_from_below_the_compaction_restarts_from_a_snapshot_and_follows_on() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    for n in 1..=4 {
        log.append("alpha", &format!("w-{n}"), json!(n)).unwrap();
    }
    log.compact("alpha", 3).unwrap();
    let mut follower = client(&running, TOKEN).follow("alpha", 1);

    let restarted = follower.next().unwrap();
    log.append("alpha", "w-5", json!(5)).unwrap();

    let snapshot = Snapshot {
        cursor: 4,
        state: json!([1, 2, 3, 4]),
    };
    assert_eq!(restarted, Followed::Restarted(snapshot));
    assert_eq!(followed_through(&mut follower, 5), [5]);
}

/// A fake authority that sends no WebSocket pings. Each connection's follow is
/// caught up at 0, then its `n`th text ping, on the `c`th connection, both
/// counted from 1, is answered with `on_ping(c, n)`. Returns the count of
/// connections too.
fn unpinging_authority(
    dir: &Path,
    on_ping: impl Fn(usize, usize) -> Option<Message> + Send + 'static,
) -> (RemoteLog, Arc<AtomicUsize>) {
    let identity = super::Identity::load_or_create(dir).unwrap();
    let config = identity.server_config().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    std::thread::spawn(move || {
        for tcp in listener.incoming() {
            let connection = counted.fetch_add(1, Ordering::SeqCst) + 1;
            let conn = rustls::ServerConnection::new(config.clone()).unwrap();
            let tls = rustls::StreamOwned::new(conn, tcp.unwrap());
            let mut socket = tungstenite::accept(tls).unwrap();
            let mut pings = 0;
            while let Ok(message) = socket.read() {
                let answer = match message.to_text() {
                    Ok(r#"{"type":"ping"}"#) => {
                        pings += 1;
                        on_ping(connection, pings)
                    }
                    Ok(text) if text.contains("follow") => {
                        Some(text_message(&json!({"type": "caught_up", "cursor": 0})))
                    }
                    _ => None,
                };
                if let Some(answer) = answer {
                    socket.send(answer).unwrap();
                }
            }
        }
    });
    let pin = Certificate::Pinned(identity.fingerprint);
    let remote = RemoteLog::new(addr.into(), pin, TOKEN).unwrap();
    (remote, connections)
}

fn text_message(frame: &Value) -> Message {
    Message::text(frame.to_string())
}

fn event(seq: usize) -> Message {
    text_message(&json!({"type": "event", "seq": seq, "write_id": format!("w-{seq}"), "body": seq}))
}

/// An authority that answers the first frame of its one connection with `answer`.
fn authority_answering(dir: &Path, answer: &'static str) -> RemoteLog {
    let identity = super::Identity::load_or_create(dir).unwrap();
    let config = identity.server_config().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut socket = tungstenite::accept(rustls::StreamOwned::new(conn, tcp)).unwrap();
        socket.read().unwrap();
        socket.send(Message::text(answer)).unwrap();
        while socket.read().is_ok() {}
    });
    let pin = Certificate::Pinned(identity.fingerprint);
    RemoteLog::new(addr.into(), pin, TOKEN).unwrap()
}

#[test]
fn a_read_whose_answer_cant_be_decoded_is_told_from_one_that_never_came() {
    for answer in [
        "not json",
        r#"{"type": "surprise"}"#,
        r#"{"type": "event", "write_id": "w-1", "body": 1}"#,
        r#"{"type": "event", "seq": 1, "body": 1}"#,
    ] {
        let dir = TempDir::new().unwrap();
        let read = authority_answering(dir.path(), answer).read_after("alpha", 0);
        assert!(
            matches!(&read, Err(LogError::Undecodable(_))),
            "{answer}: {read:?}"
        );
    }
}

const SHORT_PING_AFTER: Duration = Duration::from_millis(300);

/// Follows an authority that answers three pings with `answer` and the fourth
/// with an event, and asserts the event came on the first connection, after a
/// silence for each ping.
fn assert_idle_follow_keeps_its_connection(answer: Value) {
    let dir = TempDir::new().unwrap();
    let (remote, connections) = unpinging_authority(dir.path(), move |_, ping| match ping {
        1..=3 => Some(text_message(&answer)),
        _ => Some(event(1)),
    });
    let mut follower = remote.follow("alpha", 0).pinging_after(SHORT_PING_AFTER);
    assert_eq!(follower.next().unwrap(), Followed::CaughtUp(0));
    let silent_from = Instant::now();

    let heard = follower.next().unwrap();

    let waited = silent_from.elapsed();
    assert!(
        matches!(&heard, Followed::Event(event) if event.seq == 1),
        "{heard:?}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    assert!(waited > SHORT_PING_AFTER * 7 / 2, "waited {waited:?}");
}

#[test]
fn an_idle_follow_of_an_authority_that_answers_only_text_pings_keeps_its_connection() {
    assert_idle_follow_keeps_its_connection(json!({"type": "pong"}));
}

#[test]
fn an_idle_follow_of_a_serve_from_before_text_pings_keeps_its_connection() {
    assert_idle_follow_keeps_its_connection(
        json!({"type": "error", "code": "bad_message", "message": "unknown message type"}),
    );
}

/// Follows an authority that answers the first ping with `heard`, half a
/// silence late, and the second with event 2. Asserts the second ping came a
/// whole silence after `heard`, on the same connection.
fn assert_restarts_the_silence(heard: Message) {
    let dir = TempDir::new().unwrap();
    let (remote, connections) = unpinging_authority(dir.path(), move |_, ping| match ping {
        1 => {
            std::thread::sleep(SHORT_PING_AFTER / 2);
            Some(heard.clone())
        }
        _ => Some(event(2)),
    });
    let mut follower = remote.follow("alpha", 0).pinging_after(SHORT_PING_AFTER);
    assert_eq!(follower.next().unwrap(), Followed::CaughtUp(0));
    let silent_from = Instant::now();

    while follower.cursor() < 2 {
        follower.next().unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    let waited = silent_from.elapsed();
    assert!(waited > SHORT_PING_AFTER * 9 / 4, "waited {waited:?}");
}

#[test]
fn an_event_restarts_the_silence_as_a_pong_does() {
    assert_restarts_the_silence(event(1));
}

#[test]
fn a_websocket_ping_restarts_the_silence_as_a_pong_does() {
    assert_restarts_the_silence(Message::Ping(Default::default()));
}

/// Asserts the follow `follow` opens pings a silent authority once, then
/// reconnects when the ping goes unanswered, two silences in.
fn assert_reconnects_after_two_silences(follow: impl Fn(&RemoteLog) -> Follower) {
    // Longer than SHORT_PING_AFTER, so a third silence stands out from a slow reconnect.
    let ping_after = Duration::from_secs(1);
    let dir = TempDir::new().unwrap();
    let unanswered = Arc::new(AtomicUsize::new(0));
    let counted = unanswered.clone();
    let (remote, connections) = unpinging_authority(dir.path(), move |connection, _| {
        if connection > 1 {
            return Some(event(1));
        }
        counted.fetch_add(1, Ordering::SeqCst);
        None
    });
    let mut follower = follow(&remote).pinging_after(ping_after);
    assert_eq!(follower.next().unwrap(), Followed::CaughtUp(0));
    let silent_from = Instant::now();

    let reconnected = follower.next().unwrap();

    let waited = silent_from.elapsed();
    assert_eq!(reconnected, Followed::CaughtUp(0));
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(unanswered.load(Ordering::SeqCst), 1);
    assert!(waited > ping_after * 3 / 2, "waited {waited:?}");
    assert!(waited < ping_after * 3, "waited {waited:?}");
}

#[test]
fn a_follow_whose_ping_goes_unanswered_pings_once_and_reconnects_after_two_silences() {
    assert_reconnects_after_two_silences(|remote| remote.follow("alpha", 0));
}

#[test]
fn a_host_whose_ping_goes_unanswered_pings_once_and_reconnects_after_two_silences() {
    assert_reconnects_after_two_silences(|remote| remote.follow_as_host("alpha", 0));
}

/// The text pings an authority hears from the follow `follow` opens while it
/// sends events about a tenth of a ping interval apart, for three intervals
/// or, on coarse timers, more. Returns the whole intervals that passed too.
fn pings_while_hearing_events(follow: impl Fn(&RemoteLog) -> Follower) -> (usize, usize) {
    const EVENTS: usize = 30;
    let ping_after = Duration::from_millis(500);
    let dir = TempDir::new().unwrap();
    let identity = super::Identity::load_or_create(dir.path()).unwrap();
    let config = identity.server_config().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let pings = Arc::new(AtomicUsize::new(0));
    let counted = pings.clone();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut socket = tungstenite::accept(rustls::StreamOwned::new(conn, tcp)).unwrap();
        socket.read().unwrap();
        let caught_up = text_message(&json!({"type": "caught_up", "cursor": 0}));
        socket.send(caught_up).unwrap();
        let tcp = &socket.get_ref().sock;
        tcp.set_read_timeout(Some(ping_after / 10)).unwrap();
        let mut sent = 0;
        while sent < EVENTS {
            match socket.read() {
                Ok(message) => {
                    assert_eq!(message.to_text().unwrap(), r#"{"type":"ping"}"#);
                    counted.fetch_add(1, Ordering::SeqCst);
                    let pong = text_message(&json!({"type": "pong"}));
                    socket.send(pong).unwrap();
                }
                Err(_) => {
                    sent += 1;
                    socket.send(event(sent)).unwrap();
                }
            }
        }
    });
    let pin = Certificate::Pinned(identity.fingerprint);
    let remote = RemoteLog::new(addr.into(), pin, TOKEN).unwrap();
    let started = Instant::now();
    let mut follower = follow(&remote).pinging_after(ping_after);
    assert_eq!(follower.next().unwrap(), Followed::CaughtUp(0));

    while follower.cursor() < EVENTS as u64 {
        follower.next().unwrap();
    }

    let intervals = started.elapsed().as_millis() / ping_after.as_millis();
    (pings.load(Ordering::SeqCst), intervals as usize)
}

#[test]
fn a_host_pings_on_schedule_while_it_keeps_hearing_events() {
    let (pings, intervals) = pings_while_hearing_events(|remote| remote.follow_as_host("alpha", 0));

    assert!(
        (2..=intervals).contains(&pings),
        "{pings} pings in {intervals} intervals"
    );
}

#[test]
fn a_follow_that_is_no_host_never_pings_while_it_keeps_hearing_events() {
    let (pings, _) = pings_while_hearing_events(|remote| remote.follow("alpha", 0));

    assert_eq!(pings, 0);
}

#[test]
fn an_idle_follow_of_serve_keeps_its_connection() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "w-1", json!(1)).unwrap();
    let (remote, connections) = relayed_client(&running, None);
    let mut follower = remote.follow("alpha", 1).pinging_after(SHORT_PING_AFTER);
    assert_eq!(follower.next().unwrap(), Followed::CaughtUp(1));

    let appending = std::thread::spawn(move || {
        std::thread::sleep(SHORT_PING_AFTER * 5);
        log.append("alpha", "w-2", json!(2)).unwrap();
    });
    let heard = follower.next().unwrap();

    appending.join().unwrap();
    assert!(
        matches!(&heard, Followed::Event(event) if event.seq == 2),
        "{heard:?}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[test]
fn serve_answers_only_the_exact_text_ping_with_a_pong() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    let mut answer = |ping: &str| -> Value {
        socket.send(tungstenite::Message::text(ping)).unwrap();
        serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
    };

    assert_eq!(answer(r#"{"type":"ping"}"#), json!({"type": "pong"}));
    assert_eq!(answer(r#"{"type": "ping"}"#)["code"], "bad_message");
    assert_eq!(answer(r#"{"type":"ping"}"#), json!({"type": "pong"}));
}

/// A client whose connections reach `running` through a relay that drops the
/// `dropped`th, counted from 1. Returns the count of connections too.
fn relayed_client(running: &Running, dropped: Option<usize>) -> (RemoteLog, Arc<AtomicUsize>) {
    let served = running.addrs()[0];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    std::thread::spawn(move || {
        for near in listener.incoming() {
            let near = near.unwrap();
            let connection = counted.fetch_add(1, Ordering::SeqCst) + 1;
            if Some(connection) == dropped {
                continue;
            }
            let far = TcpStream::connect(served).unwrap();
            relay(near.try_clone().unwrap(), far.try_clone().unwrap());
            relay(far, near);
        }
    });
    let pin = Certificate::Pinned(running.fingerprint());
    let remote = RemoteLog::new(addr.into(), pin, TOKEN).unwrap();
    (remote, connections)
}

fn relay(mut from: TcpStream, mut to: TcpStream) {
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
}

#[test]
fn a_drop_during_a_restarts_snapshot_fetch_is_retried_as_any_other() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    for n in 1..=3 {
        log.append("alpha", &format!("w-{n}"), json!(n)).unwrap();
    }
    log.compact("alpha", 2).unwrap();
    let snapshot_fetch = 2;
    let (remote, _) = relayed_client(&running, Some(snapshot_fetch));
    let mut follower = remote.follow("alpha", 0);

    let restarted = follower.next().unwrap();

    let snapshot = Snapshot {
        cursor: 3,
        state: json!([1, 2, 3]),
    };
    assert_eq!(restarted, Followed::Restarted(snapshot));
    log.append("alpha", "w-4", json!(4)).unwrap();
    assert_eq!(followed_through(&mut follower, 4), [4]);
}

/// A log whose appends and compactions in [`SteppedLog::at_once`] reach the
/// serving socket's poll together, so a test decides what the poll can see.
struct SteppedLog {
    inner: InProcessLog,
    step: std::sync::Mutex<()>,
}

impl SteppedLog {
    fn at_once(&self, step: impl FnOnce(&InProcessLog)) {
        let _held = self.step.lock().unwrap();
        step(&self.inner);
    }
}

impl HerdLog for SteppedLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        let _held = self.step.lock().unwrap();
        self.inner.append(herd, write_id, body)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        let _held = self.step.lock().unwrap();
        self.inner.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        let _held = self.step.lock().unwrap();
        self.inner.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        let _held = self.step.lock().unwrap();
        self.inner.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        let _held = self.step.lock().unwrap();
        self.inner.compact(herd, through)
    }
}

/// A raw socket following `alpha` from 0, read through its `caught_up`.
fn caught_up_socket(running: &Running) -> super::client::Socket {
    let mut socket = client(running, TOKEN).socket("alpha").unwrap();
    let follow = json!({"type": "follow", "cursor": 0}).to_string();
    socket.send(tungstenite::Message::text(follow)).unwrap();
    while !socket.read().unwrap().to_string().contains("caught_up") {}
    let tcp = &socket.get_ref().sock;
    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    socket
}

fn stepped_log(dir: &Path) -> (Arc<SteppedLog>, Running) {
    let log = Arc::new(SteppedLog {
        inner: InProcessLog::new(bodies),
        step: std::sync::Mutex::new(()),
    });
    let running = serve_with_token(dir, log.clone(), TOKEN);
    (log, running)
}

#[test]
fn an_open_follow_overtaken_by_compaction_is_closed_with_cursor_compacted() {
    let dir = TempDir::new().unwrap();
    let (log, running) = stepped_log(dir.path());
    log.append("alpha", "w-1", json!(1)).unwrap();
    log.append("alpha", "w-2", json!(2)).unwrap();
    let mut socket = caught_up_socket(&running);

    log.at_once(|log| {
        log.append("alpha", "w-3", json!(3)).unwrap();
        log.append("alpha", "w-4", json!(4)).unwrap();
        log.compact("alpha", 3).unwrap();
    });

    let mut frame: Value = serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
    frame.as_object_mut().unwrap().remove("message");
    assert_eq!(
        frame,
        json!({"type": "error", "code": "cursor_compacted", "cursor": 2, "compacted": 3})
    );
    let tungstenite::Message::Close(close) = socket.read().unwrap() else {
        panic!("the socket stayed open");
    };
    assert_eq!(close.map(|frame| u16::from(frame.code)), Some(4410));
}

#[test]
fn a_follower_overtaken_by_compaction_restarts_from_a_snapshot_and_follows_on() {
    let dir = TempDir::new().unwrap();
    let (log, running) = stepped_log(dir.path());
    log.append("alpha", "w-1", json!(1)).unwrap();
    log.append("alpha", "w-2", json!(2)).unwrap();
    let mut follower = client(&running, TOKEN).follow("alpha", 0);
    assert_eq!(followed_through(&mut follower, 2), [1, 2]);

    log.at_once(|log| {
        log.append("alpha", "w-3", json!(3)).unwrap();
        log.append("alpha", "w-4", json!(4)).unwrap();
        log.compact("alpha", 3).unwrap();
    });
    let restarted = follower.next().unwrap();
    log.append("alpha", "w-5", json!(5)).unwrap();

    let snapshot = Snapshot {
        cursor: 4,
        state: json!([1, 2, 3, 4]),
    };
    assert_eq!(restarted, Followed::Restarted(snapshot));
    assert_eq!(followed_through(&mut follower, 5), [5]);
}

/// Sends a resume, at seq 2, whose follow opens once `done` answers it at seq 4 and the log is
/// compacted `through`.
fn send_overtaken_by_compaction(
    done: Value,
    through: u64,
    wait: Duration,
) -> anyhow::Result<crate::host_loop::requests::Done> {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    log.append("alpha", "w-1", json!({"kind": "note"})).unwrap();
    let laptop = client(&running, TOKEN);
    let follow = |herd: &str, cursor: u64| {
        log.append(herd, "w-2", json!({"kind": "note"})).unwrap();
        log.append(herd, "authority:done-1", done.clone()).unwrap();
        log.compact(herd, through).unwrap();
        Box::new(laptop.follow(herd, cursor)) as Box<dyn Follow>
    };
    let resume = crate::host_loop::requests::Request::Resume;
    crate::host_loop::requests::send(&laptop, &follow, "alpha", "laptop-1", &resume, None, wait)
}

fn resumed() -> Value {
    json!({"kind": "request.done", "request": 2, "verb": "resume", "code": 0, "message": "resumed alpha"})
}

#[test]
fn a_sender_overtaken_by_compaction_reads_its_answer_from_the_events_left() {
    let done = send_overtaken_by_compaction(resumed(), 3, Duration::from_secs(2)).unwrap();
    assert_eq!((done.code, done.message.as_str()), (0, "resumed alpha"));
}

#[test]
fn a_sender_whose_answer_was_compacted_says_it_may_have_been_dropped() {
    let error = send_overtaken_by_compaction(resumed(), 4, Duration::from_millis(500))
        .unwrap_err()
        .to_string();
    assert!(error.contains("request 2"), "{error}");
    assert!(error.contains("compacted"), "{error}");
}

#[test]
fn an_open_follow_at_the_compacted_seq_keeps_following() {
    let dir = TempDir::new().unwrap();
    let (log, running) = stepped_log(dir.path());
    for n in 1..=3 {
        log.append("alpha", &format!("w-{n}"), json!(n)).unwrap();
    }
    let mut socket = caught_up_socket(&running);

    log.at_once(|log| {
        log.append("alpha", "w-4", json!(4)).unwrap();
        log.compact("alpha", 3).unwrap();
    });

    let frame: Value = serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        frame,
        json!({"type": "event", "seq": 4, "write_id": "w-4", "body": 4})
    );
}

#[test]
fn serve_stamps_each_request_with_its_tokens_person_and_device_over_any_actor_in_the_body() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let phone = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "phone"),
    );
    log.append("alpha", "w-1", json!({"kind": "note"})).unwrap();
    let mut forged = request("tell");
    forged["actor"] = json!({"person": "p-owner", "device": "laptop"});
    phone.append("alpha", "phone-1", forged).unwrap();
    client(&running, TOKEN)
        .append(
            "alpha",
            "laptop-1",
            json!({"kind": "note", "actor": "kept"}),
        )
        .unwrap();

    let alice = person(&trust(dir.path()).people().unwrap(), "alice")
        .person
        .id
        .clone();
    let bodies: Vec<Value> = log
        .read_after("alpha", 1)
        .unwrap()
        .into_iter()
        .map(|e| e.body)
        .collect();
    assert_eq!(
        bodies,
        [
            json!({"kind": "request", "verb": "tell", "actor": {"person": alice, "device": "phone", "role": "operator"}}),
            json!({"kind": "note", "actor": "kept"}),
        ]
    );
}

#[test]
fn a_devices_answer_to_a_request_is_stamped_with_its_actor_and_refused_from_an_operator() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let operator = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "phone"),
    );
    let owner = client(&running, TOKEN);
    let answer = json!({
        "kind": "request.done", "request": 1, "verb": "tell", "code": 0, "message": "told",
        "actor": {"person": "p-forged", "device": "desktop"},
    });

    let refused = operator.append("alpha", "phone-done-1", answer.clone());
    assert!(
        matches!(&refused, Err(LogError::Transport(m)) if m.starts_with("forbidden")),
        "{refused:?}"
    );
    owner.append("alpha", "laptop-done-1", answer).unwrap();

    let events = log.read_after("alpha", 0).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    let owner_id = trust(dir.path())
        .people()
        .unwrap()
        .into_iter()
        .find(|view| view.person.role == Role::Owner)
        .unwrap()
        .person
        .id;
    assert_eq!(
        events[0].body["actor"],
        json!({"person": owner_id, "device": "laptop", "role": "owner"})
    );
}

#[test]
fn serve_passes_the_conformance_check_on_its_people() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let phone = paired(&running, dir.path(), Some("alice"), "phone");
    let (owner, operator) = (client(&running, TOKEN), client(&running, &phone));
    crate::herd_log::conformance::the_people_are_listed_alike_to_an_owner_and_an_operator(
        &owner,
        "laptop",
        owner.people().unwrap(),
        operator.people().unwrap(),
    );
}

#[test]
fn serve_passes_the_conformance_check_on_whose_answers_it_stamps_and_refuses() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let phone = paired(&running, dir.path(), Some("alice"), "phone");
    crate::herd_log::conformance::an_answer_is_stamped_as_its_holders_and_refused_from_an_operator(
        &client(&running, TOKEN),
        "laptop",
        &client(&running, &phone),
    );
}

#[test]
fn serve_passes_the_conformance_check_on_a_request_to_a_herd_with_no_log() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    crate::herd_log::conformance::a_request_to_a_herd_with_no_log_is_refused_and_creates_none(
        &client(&running, TOKEN),
        "laptop",
    );
    assert_eq!(log.herds().unwrap().len(), 1);
}

#[test]
fn a_request_to_a_herd_with_no_log_is_refused_by_its_write_id_on_a_socket_that_stays_open() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    let mut answer = |write_id: &str, body: Value| -> Value {
        let write = json!({"type": "write", "write_id": write_id, "body": body});
        socket
            .send(tungstenite::Message::text(write.to_string()))
            .unwrap();
        loop {
            match socket.read().unwrap() {
                tungstenite::Message::Text(text) => break serde_json::from_str(&text).unwrap(),
                tungstenite::Message::Close(frame) => panic!("closed: {frame:?}"),
                _ => continue,
            }
        }
    };

    let refused = answer("w1", json!({"kind": "request", "verb": "resume"}));
    let held = log.herds().unwrap();
    let note = answer("w2", json!({"kind": "note"}));
    let taken = answer("w1", json!({"kind": "request", "verb": "resume"}));

    assert_eq!(refused["type"], "error");
    assert_eq!(refused["code"], "unknown_herd");
    assert_eq!(refused["write_id"], "w1");
    assert_eq!(held, Vec::<String>::new());
    assert_eq!((&note["type"], &note["seq"]), (&json!("ack"), &json!(1)));
    assert_eq!((&taken["type"], &taken["seq"]), (&json!("ack"), &json!(2)));
}

#[test]
fn serve_passes_the_conformance_check_that_no_device_messages_the_shepherd() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let phone = paired(&running, dir.path(), Some("alice"), "phone");
    crate::herd_log::conformance::a_message_to_the_shepherd_is_refused_from_every_device(
        &client(&running, TOKEN),
        "laptop",
        &client(&running, &phone),
    );
}

#[test]
fn serve_passes_the_conformance_check_on_the_ids_that_name_a_publisher() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let phone = paired(&running, dir.path(), Some("alice"), "phone");
    crate::herd_log::conformance::an_id_naming_a_publisher_is_refused_but_for_its_devices_own_state(
        &client(&running, TOKEN),
        "laptop",
        &client(&running, &phone),
    );
}

/// The suite as `tests/cloud_conformance.rs` runs it: every check the socket
/// carries, through the client, on herd names of its own, against one
/// authority that all of them share. The race runs only above, on reused
/// sockets: the client opens one per append, so its 8000 appends would exhaust
/// Windows' ephemeral ports.
mod on_one_shared_authority {
    use std::sync::{Arc, OnceLock};

    use tempfile::TempDir;

    use super::{RemoteLog, Running, TOKEN, client, serve_with_token};
    use crate::herd_log::conformance::fresh_herds;
    use crate::herd_log::{HerdLog, InProcessLog, bodies, herd_log_conformance};

    fn shared() -> RemoteLog {
        static SERVED: OnceLock<(Running, TempDir)> = OnceLock::new();
        let (running, _) = SERVED.get_or_init(|| {
            let dir = TempDir::new().unwrap();
            let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(bodies));
            (serve_with_token(dir.path(), log, TOKEN), dir)
        });
        client(running, TOKEN)
    }

    herd_log_conformance!(wire without racing: |_fold| fresh_herds(Box::new(shared())), if true);
}

fn over_quota(write_id: &str) -> LogError {
    LogError::QuotaExceeded {
        write_id: write_id.into(),
        message: "20 herds per account".into(),
    }
}

fn too_fast(write_id: &str, retry_after_ms: u64) -> LogError {
    LogError::RateLimited {
        write_id: write_id.into(),
        retry_after_ms,
    }
}

fn frame_after(socket: &mut super::client::Socket, sent: Value) -> Value {
    socket
        .send(tungstenite::Message::text(sent.to_string()))
        .unwrap();
    serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
}

#[test]
fn quota_exceeded_and_rate_limited_are_frames_naming_the_write_and_the_socket_stays_open() {
    let dir = TempDir::new().unwrap();
    let log = Arc::new(crate::test_fakes::RefusingLog::new([
        over_quota("w1"),
        too_fast("w1", 250),
    ]));
    let running = serve_with_token(dir.path(), log, TOKEN);
    let mut socket = client(&running, TOKEN).socket("alpha").unwrap();
    let write = json!({"type": "write", "write_id": "w1", "body": 1});

    let frames = [
        frame_after(&mut socket, write.clone()),
        frame_after(&mut socket, write.clone()),
        frame_after(&mut socket, write),
    ];

    assert_eq!(
        frames,
        [
            json!({"type": "error", "code": "quota_exceeded", "write_id": "w1", "message": "20 herds per account"}),
            json!({"type": "error", "code": "rate_limited", "write_id": "w1", "retry_after_ms": 250,
                   "message": "the authority refused write \"w1\" with rate_limited; retry after 250 ms"}),
            json!({"type": "ack", "write_id": "w1", "seq": 1, "duplicate": false}),
        ]
    );
}

#[test]
fn the_client_reads_quota_exceeded_and_rate_limited_as_refusals_of_its_write() {
    let dir = TempDir::new().unwrap();
    let log = Arc::new(crate::test_fakes::RefusingLog::new([
        over_quota("w1"),
        too_fast("w2", 250),
    ]));
    let running = serve_with_token(dir.path(), log, TOKEN);
    let remote = client(&running, TOKEN);

    let refusals = [
        remote.append("alpha", "w1", json!(1)),
        remote.append("alpha", "w2", json!(2)),
    ];

    assert_eq!(refusals, [Err(over_quota("w1")), Err(too_fast("w2", 250))]);
}

/// A fake authority that answers its one connection's upgrade with `status` and the error `body`.
fn refusing_upgrades(dir: &Path, status: &'static str, body: Value) -> RemoteLog {
    let (fingerprint, url) = refusing_at(dir, status, body);
    RemoteLog::new(
        Address::of_url(&url).unwrap(),
        Certificate::Pinned(fingerprint),
        TOKEN,
    )
    .unwrap()
}

/// [`refusing_upgrades`]' fake authority's fingerprint and URL.
fn refusing_at(dir: &Path, status: &'static str, body: Value) -> ([u8; 32], String) {
    let identity = super::Identity::load_or_create(dir).unwrap();
    let config = identity.server_config().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && tls.read(&mut byte).unwrap() == 1 {
            head.push(byte[0]);
        }
        let body = body.to_string();
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        std::io::Write::write_all(&mut tls, reply.as_bytes()).unwrap();
        tls.conn.send_close_notify();
        let _ = std::io::Write::flush(&mut tls);
    });
    (identity.fingerprint, format!("https://{addr}"))
}

#[test]
fn an_upgrade_refused_with_403_quota_exceeded_or_429_rate_limited_refuses_the_write_it_was_for() {
    let quota_dir = TempDir::new().unwrap();
    let rate_dir = TempDir::new().unwrap();
    let over_quota_authority = refusing_upgrades(
        quota_dir.path(),
        "403 Forbidden",
        json!({"code": "quota_exceeded", "message": "20 herds per account"}),
    );
    let too_fast_authority = refusing_upgrades(
        rate_dir.path(),
        "429 Too Many Requests",
        json!({"code": "rate_limited", "message": "slow down", "retry_after_ms": 250}),
    );

    let refusals = [
        over_quota_authority.append("alpha", "w1", json!(1)),
        too_fast_authority.append("alpha", "w2", json!(2)),
    ];

    assert_eq!(refusals, [Err(over_quota("w1")), Err(too_fast("w2", 250))]);
}

#[test]
fn a_host_loop_on_a_remote_authority_publishes_to_a_joined_laptop_and_answers_its_tell() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::host_loop::HostLoop;
    use crate::host_loop::requests::{Desk, Done, People, Request, Writer};
    use crate::process::Procs;

    let desk_dir = TempDir::new().unwrap();
    let mut stores = EmbeddedAuthority::at(desk_dir.path());
    for herd in ["alpha", "beta"] {
        stores
            .herds()
            .create(herd, "repo = \"/src/app\"\n", &[], &|| Ok(()))
            .unwrap();
    }
    let member = serde_json::from_value(json!({
        "name": "lh-1", "pane_id": "w9:p9", "session_id": null, "repo": "/r",
        "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
        "created": "2026-12-17T00:00:00Z", "herd": "alpha",
    }))
    .unwrap();
    stores.ledger_mut().record(member).unwrap();
    let herdr = crate::herdr::fake::FakeHerdr::new(&[("w9", "desk")]).with_agent("lh-1");
    herdr.set_screen("w9:p9", crate::subagent_view::screens::MAIN_VIEW);
    let paths = crate::herd::Paths::under(desk_dir.path());
    let prs = crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
    let pid = std::process::id();
    let process = crate::ledger::Process {
        pid,
        start: crate::process::ProcFs.start(pid).unwrap(),
    };

    let remote_dir = TempDir::new().unwrap();
    write_devices(
        remote_dir.path(),
        &[("desktop", "tok-desktop"), ("laptop", "tok-laptop")],
    );
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: remote_dir.path().join("authority"),
        log: Arc::new(InProcessLog::new(crate::herd_state::fold)),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let desktop = client(&running, "tok-desktop");
    let laptop = client(&running, "tok-laptop");
    let host = HostLoop {
        log: &desktop,
        hosting: Some(follows_as_host(&desktop)),
        label: Writer::Device("desktop".into()),
        desk: Desk {
            authority: stores,
            paths: &paths,
            herdr: &herdr,
            procs: &crate::process::ProcFs,
            process,
            claude_dir: None,
            live: |session| session.to_string(),
            backgrounded: |_, _| None,
            spawn_waiter: |_, _| Ok(()),
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            people: People::Remote,
            notify: |_, _, _| {},
        },
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        places: Some(desk_dir.path().join("authority/host")),
        request_poll: Duration::from_millis(10),
        sharing: None,
    };

    let laptop_state = TempDir::new().unwrap();
    let mut joined = crate::joined::JoinedAuthority::new(
        Arc::new(laptop.clone()),
        laptop_state.path(),
        &[7; 32],
    );
    let stop = Arc::new(AtomicBool::new(false));
    let (herds, members, done) = std::thread::scope(|scope| {
        let stopping = stop.clone();
        scope.spawn(move || host.run(stopping));
        let deadline = Instant::now() + Duration::from_secs(20);
        let ready = |joined: &crate::joined::JoinedAuthority| {
            joined.herds().names().unwrap_or_default().len() == 2
                && shows_connected(joined, "alpha", "desktop")
        };
        while !ready(&joined) && Instant::now() < deadline {
            let _ = joined.sync();
            std::thread::sleep(Duration::from_millis(10));
        }
        let herds = joined.herds().names().unwrap();
        let members = joined.ledger().entries().unwrap();
        let follow =
            |herd: &str, cursor: u64| Box::new(laptop.follow(herd, cursor)) as Box<dyn Follow>;
        let tell = Request::Tell {
            member: "lh-1".into(),
            text: "rebase".into(),
        };
        let done = joined.send(
            &follow,
            "alpha",
            "laptop-1",
            &tell,
            None,
            Duration::from_secs(20),
        );
        stop.store(true, Ordering::SeqCst);
        (herds, members, done)
    });

    assert_eq!(herds, ["alpha", "beta"]);
    assert!(members.contains_key("lh-1"));
    assert_eq!(
        done.unwrap(),
        Done {
            code: 0,
            message: "told lh-1; it's working".into(),
            unreached: false,
        }
    );
    assert_eq!(
        herdr.prompts(),
        [("lh-1".to_string(), "rebase".to_string())]
    );
}

#[test]
fn a_publishing_devices_runner_logs_the_pane_and_handoff_another_machine_sends_for_its_member() {
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herd::Paths;
    use crate::host_loop::requests::{People, Requests, Writer};

    let laptop_dir = TempDir::new().unwrap();
    std::fs::write(laptop_dir.path().join("config.toml"), "host = \"laptop\"\n").unwrap();
    let mut stores = EmbeddedAuthority::at(laptop_dir.path());
    let definition = "repo = \"/src/app\"\n";
    stores
        .herds()
        .create("alpha", definition, &[], &|| Ok(()))
        .unwrap();
    let record = serde_json::from_value(json!({
        "name": "tab-1", "pane_id": "w9:p9", "session_id": null, "repo": "/r",
        "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
        "created": "2026-12-17T00:00:00Z", "herd": "alpha", "host": "tablet",
    }))
    .unwrap();
    stores.ledger_mut().record(record).unwrap();
    let herdr = crate::herdr::fake::FakeHerdr::new(&[]);
    let paths = Paths::under(laptop_dir.path());
    let desk = crate::test_fakes::desk(stores, &paths, &herdr, People::Remote);

    let served_dir = TempDir::new().unwrap();
    write_devices(
        served_dir.path(),
        &[("laptop", "tok-laptop"), ("tablet", "tok-tablet")],
    );
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: served_dir.path().join("authority"),
        log: log.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let (laptop, tablet) = (
        client(&running, "tok-laptop"),
        client(&running, "tok-tablet"),
    );
    let defined = json!({"kind": "herd.defined", "definition": definition, "prompts": {}});
    laptop.append("alpha", "laptop-adopt-1", defined).unwrap();
    let mut hosting = laptop.follow_as_host("alpha", 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    let at = "2026-12-21T10:00:00Z";
    let sent = [
        (
            "tablet-1",
            json!({"kind": "request", "verb": "pane_state", "member": "tab-1", "state": "blocked"}),
        ),
        (
            "tablet-2",
            json!({"kind": "request", "verb": "handoff_written", "member": "tab-1", "written_at": at}),
        ),
    ];
    let [pane, handoff] = sent.map(|(id, body)| match tablet.append("alpha", id, body) {
        Ok(Appended::New(seq)) => seq,
        other => panic!("{id}: {other:?}"),
    });

    let dropped = Requests::new(Writer::Device("laptop".into()), None).pass(&laptop, &desk);

    assert_eq!(dropped, Vec::<String>::new());
    let answers: Vec<Value> = log
        .read_after("alpha", 0)
        .unwrap()
        .into_iter()
        .filter(|e| e.body["kind"] == "request.done")
        .map(|e| json!([e.body["code"], e.body["message"]]))
        .collect();
    assert_eq!(answers.len(), 2);
    assert!(answers.iter().all(|a| a[0] == 0), "{answers:?}");
    let state = log.snapshot("alpha").unwrap().state;
    assert_eq!(state["panes"]["tab-1"], "blocked");
    assert_eq!(state["handoffs"]["tab-1"], json!({"written_at": at}));
    let written_as = |kind: &str| -> Vec<String> {
        let events = log.read_after("alpha", 0).unwrap().into_iter();
        let of_kind = events.filter(|e| e.body["kind"] == kind);
        of_kind.map(|e| e.write_id).collect()
    };
    assert_eq!(written_as("pane.state"), [format!("laptop-pane-{pane}")]);
    assert_eq!(
        written_as("handoff.written"),
        [format!("laptop-handoff-{handoff}")]
    );
}

#[test]
fn a_laptop_hosting_a_herd_on_a_desktops_serve_publishes_it_and_alone_answers_for_it() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herd::Paths;
    use crate::herdr::fake::{FakeHerdr, FakeSubscriber};
    use crate::host_loop::HostLoop;
    use crate::host_loop::requests::{Done, People, Request, Writer};
    use crate::joined::JoinedAuthority;

    let (desk_dir, laptop_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let stores = |dir: &TempDir, herd: &str, member: &str| {
        let mut stores = EmbeddedAuthority::at(dir.path());
        let definition = "repo = \"/src/app\"\n";
        stores
            .herds()
            .create(herd, definition, &[], &|| Ok(()))
            .unwrap();
        let record = json!({
            "name": member, "pane_id": "w9:p9", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "herd": herd,
        });
        let record = serde_json::from_value(record).unwrap();
        stores.ledger_mut().record(record).unwrap();
        stores
    };
    let desk_stores = stores(&desk_dir, "beta", "desk-1");
    let laptop_stores = stores(&laptop_dir, "alpha", "lap-1");
    let herdr = |member: &str| {
        let herdr = FakeHerdr::new(&[("w9", "ws")]).with_agent(member);
        herdr.set_screen("w9:p9", crate::subagent_view::screens::MAIN_VIEW);
        herdr
    };
    let (desk_herdr, laptop_herdr) = (herdr("desk-1"), herdr("lap-1"));
    let desk_paths = Paths::under(desk_dir.path());
    let laptop_paths = Paths::under(laptop_dir.path());

    let served_dir = TempDir::new().unwrap();
    write_devices(
        served_dir.path(),
        &[("laptop", "tok-laptop"), ("tablet", "tok-tablet")],
    );
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: served_dir.path().join("authority"),
        log: log.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let laptop = client(&running, "tok-laptop");
    let tablet = client(&running, "tok-tablet");
    let serve_loop = HostLoop {
        log: &*log,
        hosting: None,
        label: Writer::Authority,
        desk: crate::test_fakes::desk(desk_stores, &desk_paths, &desk_herdr, People::Remote),
        watch: crate::tui::watcher::watch(FakeSubscriber::default()),
        places: None,
        request_poll: Duration::from_millis(10),
        sharing: None,
    };
    let laptop_loop = HostLoop {
        log: &laptop,
        hosting: Some(follows_as_host(&laptop)),
        label: Writer::Device("laptop".into()),
        desk: crate::test_fakes::desk(laptop_stores, &laptop_paths, &laptop_herdr, People::Remote),
        watch: crate::tui::watcher::watch(FakeSubscriber::default()),
        places: Some(laptop_dir.path().join("authority/host")),
        request_poll: Duration::from_millis(10),
        sharing: None,
    };

    let tablet_state = TempDir::new().unwrap();
    let mut joined = JoinedAuthority::new(Arc::new(tablet.clone()), tablet_state.path(), &[7; 32]);
    let stop = Arc::new(AtomicBool::new(false));
    let told = std::thread::scope(|scope| {
        let _stopping = StopOnDrop(&stop);
        for host in [serve_loop, laptop_loop] {
            let stopping = stop.clone();
            scope.spawn(move || host.run(stopping));
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let ready = |joined: &JoinedAuthority| {
            joined.ledger().entries().unwrap().len() == 2
                && shows_connected(joined, "alpha", "laptop")
        };
        while !ready(&joined) && Instant::now() < deadline {
            let _ = joined.sync();
            std::thread::sleep(Duration::from_millis(10));
        }
        let follow =
            |herd: &str, cursor: u64| Box::new(tablet.follow(herd, cursor)) as Box<dyn Follow>;
        let tell = Request::Tell {
            member: "lap-1".into(),
            text: "rebase".into(),
        };
        let (herd, host) = joined.addressee("lap-1").expect("alpha is published");
        let told = joined.send(
            &follow,
            &herd,
            "tablet-1",
            &tell,
            host.as_deref(),
            Duration::from_secs(20),
        );
        // Long enough for serve's mirror and runner to pass over alpha again.
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::SeqCst);
        told
    });

    assert_eq!(
        told.unwrap(),
        Done {
            code: 0,
            message: "told lap-1; it's working".into(),
            unreached: false,
        }
    );
    let prompted = [("lap-1".to_string(), "rebase".to_string())];
    assert_eq!(laptop_herdr.prompts(), prompted);
    assert_eq!(desk_herdr.prompts(), []);
    let alpha = log.read_after("alpha", 0).unwrap();
    let by_serve: Vec<&Event> = (alpha.iter())
        .filter(|e| e.write_id.starts_with("authority:") && e.body["kind"] != "host.state")
        .collect();
    assert!(by_serve.is_empty(), "{by_serve:?}");
    assert_eq!(answers(&*log), [Some(0)]);
    let entries = joined.ledger().entries().unwrap();
    assert_eq!(entries["lap-1"].host.as_deref(), Some("laptop"));
    assert_eq!(entries["desk-1"].host, None);
}

#[test]
fn a_joined_hosts_worker_reporting_through_a_cut_connection_reaches_the_desktop_once() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::host_loop::outbox::Outbox;
    use crate::host_loop::requests::{Desk, People, Writer};
    use crate::host_loop::{HostLoop, MembersHost};
    use crate::joined::{Dirs, JoinedAuthority, Members};
    use crate::process::Procs;
    use crate::report::Kind;

    let desk_dir = TempDir::new().unwrap();
    std::fs::write(desk_dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let desk = EmbeddedAuthority::at(desk_dir.path());
    desk.herds()
        .create("alpha", JOINED_HERD, &[], &|| Ok(()))
        .unwrap();
    let desk_paths = crate::herd::Paths::under(desk_dir.path());
    let desk_herdr = crate::herdr::fake::FakeHerdr::new(&[("w1", "desk")]);
    let prs = crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
    let pid = std::process::id();
    let process = crate::ledger::Process {
        pid,
        start: crate::process::ProcFs.start(pid).unwrap(),
    };
    let served: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    write_devices(desk_dir.path(), &[("laptop", "tok-laptop")]);
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: desk_dir.path().join("authority"),
        log: served.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let desktop = HostLoop {
        log: &*served,
        hosting: None,
        label: Writer::Authority,
        desk: Desk {
            authority: desk.clone(),
            paths: &desk_paths,
            herdr: &desk_herdr,
            procs: &crate::process::ProcFs,
            process,
            claude_dir: None,
            live: |session| session.to_string(),
            backgrounded: |_, _| None,
            spawn_waiter: |_, _| Ok(()),
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            people: People::Local,
            notify: |_, _, _| {},
        },
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        places: None,
        request_poll: Duration::from_millis(10),
        sharing: None,
    };

    let laptop_dir = TempDir::new().unwrap();
    let (state, config) = (
        laptop_dir.path().join("state"),
        laptop_dir.path().join("config"),
    );
    let repo = laptop_dir.path().join("app");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let url = format!("https://{}", running.addrs()[0]);
    let joined = format!("authority = {url:?}\nhost = \"laptop\"\n[repos]\nalpha = {repo:?}\n");
    std::fs::write(config.join("config.toml"), joined).unwrap();
    let key = running.fingerprint();
    let laptop_log: Arc<dyn HerdLog> = Arc::new(client(&running, "tok-laptop"));
    let dirs = Dirs {
        state: &state,
        config: &config,
        home: laptop_dir.path(),
    };
    let laptop_herdr = crate::herdr::fake::FakeHerdr::new(&[("w1", "lap")]);
    let outbox = Outbox::in_state(&state);
    let add = crate::herd::AddRequest {
        herd: "alpha".into(),
        template: "pr".into(),
        params: vec!["7".into()],
        claude_args: vec![],
        ready_timeout: Duration::from_secs(60),
        return_pane: None,
        focus: false,
        sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
        requester: None,
    };

    let link = Arc::new(Cuttable::new(laptop_log.clone()));
    let hosting_log = client(&running, "tok-laptop");
    let hosting: Arc<crate::joined::Follows> = Arc::new(move |herd: &str, cursor: u64| {
        Box::new(hosting_log.follow_as_host(herd, cursor)) as Box<dyn Follow>
    });
    let desk_paths = crate::herd::Paths::under(laptop_dir.path());
    let laptop = || MembersHost {
        log: link.clone(),
        hosting: hosting.clone(),
        key,
        url: &url,
        dirs,
        desk: crate::test_fakes::desk(
            EmbeddedAuthority::new(&state, Some(&config)),
            &desk_paths,
            &laptop_herdr,
            People::Remote,
        ),
        places: None,
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        poll: Duration::from_millis(10),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let laptop_stop = AtomicBool::new(false);
    let mut on_laptop = vec![];
    let deadline = Instant::now() + Duration::from_secs(20);
    std::thread::scope(|scope| {
        let stopping = stop.clone();
        scope.spawn(move || desktop.run(stopping));
        let _stop_on_panic = StopOnDrop(&stop);
        let mut fold = JoinedAuthority::new(laptop_log.clone(), &state, &key);
        while !fold.states().contains_key("alpha") && Instant::now() < deadline {
            let _ = fold.sync();
            std::thread::sleep(Duration::from_millis(10));
        }

        let hosting_laptop = scope.spawn(|| laptop().run(&laptop_stop));
        let _stop_laptop_on_panic = StopOnDrop(&laptop_stop);

        let mut adding = crate::joined::hosting(dirs, &key, &url, Members::Every).unwrap();
        let laptop_paths = crate::herd::Paths {
            home: laptop_dir.path().to_path_buf(),
            ..crate::herd::Paths::of(&adding).unwrap()
        };
        let mailboxes = adding.mailboxes().shared();
        let locks = laptop_paths.locks();
        let added = crate::herd::add(
            &laptop_herdr,
            adding.ledger_mut(),
            &locks,
            &*mailboxes,
            &laptop_paths,
            &add,
            Some("w1"),
        )
        .unwrap();
        assert_eq!(added.name, "pr-7");
        outbox.queue(&adding, dirs.home, None).unwrap();
        let on_desk = || desk.ledger().entries().unwrap().contains_key("pr-7");
        while !on_desk() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        link.cut(true);
        let reporting = crate::joined::hosting(dirs, &key, &url, Members::Own).unwrap();
        let reporter = crate::report::Reporter {
            own_pane: None,
            own_lineage: &[],
            own_socket: None,
            as_name: Some("pr-7"),
        };
        let ledger = reporting.ledger();
        crate::report::report(
            ledger,
            reporting.mailboxes(),
            &reporter,
            Kind::Done,
            "merged",
            SystemTime::now(),
        )
        .unwrap();
        outbox.queue(&reporting, dirs.home, None).unwrap();
        // Passes of the laptop's host, each failing to send.
        std::thread::sleep(Duration::from_millis(300));
        let (while_cut, _) = desk.mailboxes().history("pr-7").unwrap();
        assert!(
            while_cut.iter().all(|e| e.report().is_none()),
            "{while_cut:?}"
        );

        link.cut(false);
        let reached = || {
            let (history, _) = desk.mailboxes().history("pr-7").unwrap();
            let reported = history.iter().any(|e| e.report().is_some());
            let answers = answers(&*served);
            let fold = served
                .snapshot("alpha")
                .map(|s| s.state)
                .unwrap_or_default();
            let published = fold["mailboxes"]["pr-7"]
                .as_array()
                .is_some_and(|m| m.len() == history.len());
            reported && published && !answers.is_empty() && answers.iter().all(Option::is_some)
        };
        while !reached() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        laptop_stop.store(true, Ordering::SeqCst);
        hosting_laptop.join().unwrap();
        on_laptop = reporting.mailboxes().history("pr-7").unwrap().0;
        let head = written(&*served, "alpha");
        std::fs::remove_file(state.join("authority/outbox/alpha.sent")).unwrap();
        assert_eq!(
            outbox.send(&*laptop_log, SystemTime::now()),
            Vec::<String>::new()
        );
        assert_eq!(written(&*served, "alpha"), head);
        // Past a mirror pass, so the desktop runs and publishes anything sent twice.
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::SeqCst);
    });

    let ledger = desk.ledger().entries().unwrap();
    assert_eq!(ledger["pr-7"].host.as_deref(), Some("laptop"));
    let (history, _) = desk.mailboxes().history("pr-7").unwrap();
    assert_eq!(history, on_laptop);
    let reports: Vec<_> = history.iter().filter_map(|e| e.report()).collect();
    assert_eq!(reports, [(Kind::Done, "merged")]);
    let events = served.read_after("alpha", 0).unwrap();
    let published = |kind: &str| {
        let of_worker = events.iter().filter(|e| e.body["member"] == "pr-7");
        of_worker
            .filter(|e| e.body["kind"] == kind)
            .map(|e| e.write_id.starts_with("authority:"))
            .collect::<Vec<_>>()
    };
    assert_eq!(published("ledger.member_set"), [true]);
    assert_eq!(published("mailbox.appended"), vec![true; history.len()]);
    let reports_sent = events.iter().filter(|e| {
        let body = &e.body;
        body["verb"] == "mailbox_append" && body["entry"].to_string().contains("merged")
    });
    assert_eq!(reports_sent.count(), 1);
    let answers = answers(&*served);
    assert!(
        !answers.is_empty() && answers.iter().all(|code| *code == Some(0)),
        "{answers:?}"
    );
}

/// A link to an authority that can be cut: while cut, every call fails as unreachable.
struct Cuttable {
    log: Arc<dyn HerdLog>,
    cut: std::sync::atomic::AtomicBool,
}

impl Cuttable {
    fn new(log: Arc<dyn HerdLog>) -> Self {
        Cuttable {
            log,
            cut: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn cut(&self, cut: bool) {
        self.cut.store(cut, std::sync::atomic::Ordering::SeqCst);
    }

    fn up(&self) -> Result<&dyn HerdLog, LogError> {
        match self.cut.load(std::sync::atomic::Ordering::SeqCst) {
            true => Err(LogError::Transport("the connection was cut".into())),
            false => Ok(&*self.log),
        }
    }
}

impl HerdLog for Cuttable {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        self.up()?.append(herd, write_id, body)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.up()?.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.up()?.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.up()?.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.up()?.compact(herd, through)
    }
}

/// Sets its flag when dropped, so a panic in a scope stops the loops it would wait for.
struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

const JOINED_HERD: &str = r#"
repo = "/src/app"

[template.pr]
params = ["number"]
name = "pr-{number}"
prompt = "You're {name} in {herd}. Review PR {number}."
"#;

/// alpha's requests, each with the code of its `request.done`, if answered.
fn answers(log: &dyn HerdLog) -> Vec<Option<i64>> {
    let events = log.read_after("alpha", 0).unwrap_or_default();
    let code = |seq: u64| {
        let done = events
            .iter()
            .find(|e| e.body["kind"] == "request.done" && e.body["request"].as_u64() == Some(seq));
        done.and_then(|e| e.body["code"].as_i64())
    };
    let requests = events.iter().filter(|e| e.body["kind"] == "request");
    requests.map(|e| code(e.seq)).collect()
}

#[test]
fn a_request_addressed_to_a_host_is_taken_only_while_that_host_follows_the_herd_as_its_host() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let (log, running) = served_log(dir.path());
    write_devices(dir.path(), &[("laptop", TOKEN), ("phone", "tok-phone")]);
    let (phone, laptop) = (client(&running, "tok-phone"), client(&running, TOKEN));
    phone
        .append("alpha", "phone-0", json!({"kind": "note"}))
        .unwrap();
    let to = |host: &str| json!({"kind": "request", "verb": "resume", "host": host});
    let refused = |write_id: &str| match phone.append("alpha", write_id, to("laptop")) {
        Err(LogError::HostNotConnected(host)) => host == "laptop",
        _ => false,
    };

    let first = refused("phone-1");
    let mut watching = laptop.follow("alpha", 0);
    while !matches!(watching.next(), Ok(Followed::CaughtUp(_))) {}
    let while_watched = refused("phone-2");
    let mut hosting = laptop.follow_as_host("alpha", 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    let taken = phone.append("alpha", "phone-3", to("laptop"));
    let own = phone.append("alpha", "phone-4", to("desk"));
    hosting.drop_connection();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tries = 0;
    while !refused(&format!("phone-after-{tries}")) && Instant::now() < deadline {
        tries += 1;
        std::thread::sleep(Duration::from_millis(20));
    }

    assert!(first && while_watched);
    assert!(taken.is_ok() && own.is_ok(), "{taken:?} {own:?}");
    assert!(
        Instant::now() < deadline,
        "still taken after the host's socket dropped"
    );
    let hosts: Vec<Value> = log
        .read_after("alpha", 0)
        .unwrap()
        .into_iter()
        .filter_map(|e| e.body.get("host").cloned())
        .collect();
    assert_eq!(hosts.len(), 2 + tries);
}

#[test]
fn a_stopped_hosting_follow_of_a_quiet_herd_ends_and_its_device_is_no_longer_connected() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    write_devices(dir.path(), &[("laptop", TOKEN), ("phone", "tok-phone")]);
    let (phone, laptop) = (client(&running, "tok-phone"), client(&running, TOKEN));
    phone
        .append("alpha", "phone-0", json!({"kind": "note"}))
        .unwrap();
    let stop = crate::herd_log::FollowStop::default();
    let mut hosting = laptop.follow_as_host("alpha", 0);
    hosting.stopped_by(&stop);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    let (ended, end) = std::sync::mpsc::channel();
    std::thread::spawn(move || ended.send(hosting.next().is_err()));

    stop.stop();

    // Sooner than its next ping, and with no event to wake it.
    assert_eq!(end.recv_timeout(Duration::from_secs(10)), Ok(true));
    let to = json!({"kind": "request", "verb": "resume", "host": "laptop"});
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tries = 0;
    while !matches!(
        phone.append("alpha", &format!("phone-after-{tries}"), to.clone()),
        Err(LogError::HostNotConnected(_))
    ) {
        assert!(Instant::now() < deadline, "still taken after the stop");
        tries += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_client_sending_to_a_host_that_isnt_connected_is_refused_at_once_with_code_2() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    laptop
        .append("alpha", "laptop-0", json!({"kind": "note"}))
        .unwrap();
    let follow = |herd: &str, cursor: u64| Box::new(laptop.follow(herd, cursor)) as Box<dyn Follow>;
    let resume = crate::host_loop::requests::Request::Resume;
    let wait = Duration::from_secs(600);

    let started = Instant::now();
    let done = crate::host_loop::requests::send(
        &laptop,
        &follow,
        "alpha",
        "laptop-1",
        &resume,
        Some("cloud"),
        wait,
    )
    .unwrap();

    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(done.code, 2);
    assert_eq!(done.message, "refused: host cloud is not connected");
    assert_eq!(log.read_after("alpha", 0).unwrap().len(), 1);
}

#[test]
fn a_joined_host_runs_a_tell_addressed_to_it_once_and_refuses_one_naming_another_hosts_member() {
    use std::sync::atomic::AtomicBool;

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::host_loop::MembersHost;
    use crate::host_loop::requests::{People, Request, send};
    use crate::joined::Dirs;

    let desk_dir = TempDir::new().unwrap();
    std::fs::write(desk_dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let served: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    write_devices(
        desk_dir.path(),
        &[("laptop", "tok-laptop"), ("phone", "tok-phone")],
    );
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: desk_dir.path().join("authority"),
        log: served.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let definition = json!({"kind": "herd.defined", "definition": JOINED_HERD, "prompts": {}});
    served
        .append("alpha", "authority:adopt-1", definition)
        .unwrap();
    let lh_1 = json!({"kind": "ledger.member_set", "member": "lh-1", "record": hosted_member("lh-1", None)});
    served.append("alpha", "authority:adopt-2", lh_1).unwrap();

    let laptop_dir = TempDir::new().unwrap();
    let (state, config) = (
        laptop_dir.path().join("state"),
        laptop_dir.path().join("config"),
    );
    std::fs::create_dir_all(&config).unwrap();
    let url = format!("https://{}", running.addrs()[0]);
    std::fs::write(
        config.join("config.toml"),
        format!("authority = {url:?}\nhost = \"laptop\"\n"),
    )
    .unwrap();
    let mut own = EmbeddedAuthority::new(&state, Some(&config));
    let pr_7 = serde_json::from_value(hosted_member("pr-7", Some("laptop"))).unwrap();
    own.ledger_mut().record(pr_7).unwrap();
    let laptop_herdr = crate::herdr::fake::FakeHerdr::new(&[("w9", "lap")]).with_agent("pr-7");
    laptop_herdr.set_screen("w9:p9", crate::subagent_view::screens::MAIN_VIEW);
    let laptop_log = client(&running, "tok-laptop");
    let hosting_log = laptop_log.clone();
    let laptop_paths = crate::herd::Paths::under(laptop_dir.path());
    let laptop = MembersHost {
        log: Arc::new(laptop_log),
        hosting: Arc::new(move |herd: &str, cursor: u64| {
            Box::new(hosting_log.follow_as_host(herd, cursor)) as Box<dyn Follow>
        }),
        key: running.fingerprint(),
        url: &url,
        dirs: Dirs {
            state: &state,
            config: &config,
            home: laptop_dir.path(),
        },
        desk: crate::test_fakes::desk(own, &laptop_paths, &laptop_herdr, People::Remote),
        places: Some(state.join("places")),
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        poll: Duration::from_millis(10),
    };
    let phone = client(&running, "tok-phone");
    let tell = |member: &str, write_id: &str| {
        let follow =
            |herd: &str, cursor: u64| Box::new(phone.follow(herd, cursor)) as Box<dyn Follow>;
        let request = Request::Tell {
            member: member.into(),
            text: "rebase".into(),
        };
        let wait = Duration::from_secs(20);
        send(
            &phone,
            &follow,
            "alpha",
            write_id,
            &request,
            Some("laptop"),
            wait,
        )
        .unwrap()
    };

    let stop = AtomicBool::new(false);
    let (told, again, elsewhere) = std::thread::scope(|scope| {
        let telling = scope.spawn(|| {
            let _stop_when_done = StopOnDrop(&stop);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut told = tell("pr-7", "phone-1");
            let mut tries = 0;
            while told.code == 2 && Instant::now() < deadline {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
                told = tell("pr-7", &format!("phone-1-{tries}"));
            }
            let again = tell("pr-7", &format!("phone-1-{tries}"));
            let elsewhere = tell("lh-1", "phone-2");
            (told, again, elsewhere)
        });
        laptop.run(&stop);
        telling.join().unwrap()
    });

    assert_eq!(
        (told.code, told.message.as_str()),
        (0, "told pr-7; it's working")
    );
    assert_eq!(again, told);
    assert_eq!(
        laptop_herdr.prompts(),
        [("pr-7".to_string(), "rebase".to_string())]
    );
    assert_eq!(elsewhere.code, 2);
    // A desktop record names no host, so the laptop's fold gives it the authority URL's.
    assert_eq!(
        elsewhere.message,
        "refused: lh-1 runs on 127.0.0.1, not laptop"
    );
    let events = served.read_after("alpha", 0).unwrap();
    let answers: Vec<&str> = events
        .iter()
        .filter(|e| e.body["kind"] == "request.done")
        .map(|e| e.write_id.as_str())
        .collect();
    assert!(
        answers.len() == 2 && answers.iter().all(|id| id.starts_with("laptop-done-")),
        "{answers:?}"
    );
}

fn hosted_member(name: &str, host: Option<&str>) -> Value {
    json!({
        "name": name, "pane_id": "w9:p9", "session_id": null, "repo": "/r",
        "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
        "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": host,
    })
}

#[test]
fn a_retry_of_an_addressed_request_that_landed_is_a_duplicate_once_its_host_is_gone() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let laptop = client(&running, TOKEN);
    laptop
        .append("alpha", "laptop-0", json!({"kind": "note"}))
        .unwrap();
    let resume = json!({"kind": "request", "verb": "resume", "host": "laptop"});
    let mut hosting = laptop.follow_as_host("alpha", 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    let first = laptop.append("alpha", "laptop-1", resume.clone()).unwrap();
    hosting.drop_connection();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut probes = 0;
    let mut gone = || {
        probes += 1;
        let probe = laptop.append("alpha", &format!("laptop-probe-{probes}"), resume.clone());
        matches!(probe, Err(LogError::HostNotConnected(_)))
    };
    while !gone() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }

    let retried = laptop.append("alpha", "laptop-1", resume);

    assert!(matches!(first, Appended::New(_)), "{first:?}");
    assert_eq!(retried.unwrap(), Appended::Duplicate(2));
}

#[test]
fn an_operators_hosting_follow_does_not_connect_its_device() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    let operator = client(
        &running,
        &paired(&running, dir.path(), Some("alice"), "alices-laptop"),
    );
    let owner = client(&running, TOKEN);
    owner
        .append("alpha", "laptop-0", json!({"kind": "note"}))
        .unwrap();
    let mut hosting = operator.follow_as_host("alpha", 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}

    let to_alice = json!({"kind": "request", "verb": "resume", "host": "alices-laptop"});
    let refused = owner.append("alpha", "laptop-1", to_alice);

    assert!(
        matches!(&refused, Err(LogError::HostNotConnected(host)) if host == "alices-laptop"),
        "{refused:?}"
    );
}

#[test]
fn serve_pairs_its_own_cli_as_its_label_anew_at_each_start_revoking_a_device_so_named() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    write_devices(
        dir.path(),
        &[("laptop", TOKEN), ("desk", "tok-desk-paired")],
    );

    let first = start_on(dir.path());
    let local = super::local(dir.path()).unwrap();
    let read = local.log.herds();
    let token = |dir: &Path| {
        let text = std::fs::read_to_string(dir.join("authority/local.json")).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let first_token = token(dir.path());
    drop(first);
    let _second = start_on(dir.path());
    let trust = trust(dir.path());

    assert_eq!(local.device, "desk");
    assert!(read.is_ok(), "{read:?}");
    assert!(trust.authorize("tok-desk-paired").unwrap().is_none());
    assert!(trust.authorize(&first_token).unwrap().is_none());
    let holder = trust.authorize(&token(dir.path())).unwrap().unwrap();
    assert_eq!((holder.device.as_str(), holder.role), ("desk", Role::Owner));
    let own: Vec<String> = (trust.devices().unwrap().into_iter())
        .filter(|d| d.local)
        .map(|d| d.name)
        .collect();
    assert_eq!(own, ["desk"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = std::fs::metadata(dir.path().join("authority/local.json")).unwrap();
        assert_eq!(file.permissions().mode() & 0o077, 0);
    }
}

#[test]
fn no_pairing_takes_the_authoritys_own_name_even_once_its_device_is_revoked() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let (_log, running) = served_log(dir.path());
    let code = trust(dir.path())
        .issue(SystemTime::now(), None)
        .unwrap()
        .code;

    let paired = refused_with(pair(&running, &code, "desk"));
    assert!(trust(dir.path()).revoke("desk").unwrap());
    let revoked = refused_with(pair(&running, &code, "desk"));

    assert_eq!(
        (paired.as_str(), revoked.as_str()),
        ("device_exists", "device_exists")
    );
    assert!(pair(&running, &code, "desk-2").is_ok());
}

#[test]
fn the_authoritys_own_device_may_send_a_request_but_never_answer_one() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let (log, _running) = served_log(dir.path());
    log.append("alpha", "w-1", json!({"kind": "note"})).unwrap();
    let local = super::local(dir.path()).unwrap();
    let resume = json!({"kind": "request", "verb": "resume"});
    let sent = local.log.append("alpha", "desk-1", resume).unwrap();
    let done = json!({"kind": "request.done", "request": 2, "code": 0, "message": "resumed"});

    let answered = local.log.append("alpha", "desk-2", done);

    assert_eq!(sent, Appended::New(2));
    assert!(
        matches!(&answered, Err(LogError::Transport(m)) if m.starts_with("forbidden: desk is the authority's own name")),
        "{answered:?}"
    );
    assert_eq!(log.read_after("alpha", 0).unwrap().len(), 2);
}

const ADDRESSED_HERD: &str = r#"
repo = "/src/app"
workspace = "lap"

[template.pr]
params = ["number"]
name = "pr-{number}"
prompt = "You're {name} in {herd}. Review PR {number}."
"#;

/// What an operation printed, both streams in order.
#[derive(Default)]
struct Printed(Vec<String>);

impl crate::broker::Sink for Printed {
    fn out(&mut self, text: &str) {
        self.0.push(text.into());
    }

    fn err(&mut self, text: &str) {
        self.0.push(text.into());
    }
}

/// The desktop, serving herd `alpha`, and a laptop joined to it, as a test
/// drives them while both run.
struct Pair<'a> {
    desk: &'a crate::authority::EmbeddedAuthority,
    desk_herdr: &'a crate::herdr::fake::FakeHerdr,
    laptop_herdr: &'a crate::herdr::fake::FakeHerdr,
    served: &'a dyn HerdLog,
    /// Runs an operation on the desktop as its CLI does, with what it printed.
    on_desk: &'a dyn Fn(&crate::broker::Op) -> (i32, Vec<String>),
    /// pr-7's record in the laptop's own ledger.
    on_laptop: &'a dyn Fn() -> Option<AgentRecord>,
    /// With `true`, cuts the laptop's follows of the herds as their host, as
    /// a network drop would, and keeps them cut until called with `false`.
    cut_laptop: &'a dyn Fn(bool),
    /// `loopherd status` on the desktop, as text.
    status_on_desk: &'a dyn Fn() -> String,
}

impl Pair<'_> {
    /// Adds pr-7 on the laptop from the desktop, once the laptop is connected,
    /// and waits for the laptop to publish it; returns the add's answer.
    fn add_on_laptop(&self, deadline: Instant) -> (i32, Vec<String>) {
        let not_connected = |(code, lines): &(i32, Vec<String>)| {
            *code == 2 && lines.iter().any(|l| l.ends_with("is not connected"))
        };
        let mut added = (self.on_desk)(&add_on("laptop"));
        while not_connected(&added) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            added = (self.on_desk)(&add_on("laptop"));
        }
        while self.on_desk_record().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        added
    }

    /// pr-7's record in the desktop's ledger.
    fn on_desk_record(&self) -> Option<AgentRecord> {
        use crate::authority::Authority;
        self.desk.ledger().entries().unwrap().remove("pr-7")
    }
}

fn add_on(host: &str) -> crate::broker::Op {
    crate::broker::Op::Add {
        herd: "alpha".into(),
        template: "pr".into(),
        params: vec!["7".into()],
        claude_args: vec![],
        dry_run: false,
        ready_timeout_secs: 5,
        no_focus: false,
        host: Some(host.into()),
    }
}

/// Runs `drive` with the desktop serving herd `alpha`, defined as
/// `definition`, and a laptop joined to it, both running.
fn desk_and_laptop(definition: &str, drive: impl FnOnce(&Pair) + Send) {
    use std::sync::atomic::AtomicBool;

    use crate::addressed::Addressed;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::broker::{Caller, Ctx, Op};
    use crate::host_loop::requests::{Desk, People, Writer};
    use crate::host_loop::{HostLoop, MembersHost};
    use crate::joined::{Dirs, Members};
    use crate::process::Procs;

    let desk_dir = TempDir::new().unwrap();
    std::fs::write(desk_dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let desk = EmbeddedAuthority::at(desk_dir.path());
    desk.herds()
        .create("alpha", definition, &[], &|| Ok(()))
        .unwrap();
    let desk_paths = crate::herd::Paths::under(desk_dir.path());
    let desk_herdr = crate::herdr::fake::FakeHerdr::new(&[("w1", "desk")]);
    let prs = crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
    let pid = std::process::id();
    let process = crate::ledger::Process {
        pid,
        start: crate::process::ProcFs.start(pid).unwrap(),
    };
    let served: Arc<dyn HerdLog> = Arc::new(
        JournaledLog::open(&super::log_dir(desk_dir.path()), crate::herd_state::fold).unwrap(),
    );
    write_devices(desk_dir.path(), &[("laptop", "tok-laptop")]);
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: desk_dir.path().join("authority"),
        log: served.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let desktop = HostLoop {
        log: &*served,
        hosting: None,
        label: Writer::Authority,
        desk: Desk {
            authority: desk.clone(),
            paths: &desk_paths,
            herdr: &desk_herdr,
            procs: &crate::process::ProcFs,
            process,
            claude_dir: None,
            live: |session| session.to_string(),
            backgrounded: |_, _| None,
            spawn_waiter: |_, _| Ok(()),
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            people: People::Local,
            notify: |_, _, _| {},
        },
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        places: None,
        request_poll: Duration::from_millis(10),
        sharing: None,
    };
    let elsewhere = Addressed::serving(
        desk_dir.path().to_path_buf(),
        super::log_dir(desk_dir.path()),
        "desk".into(),
    );
    let on_desk = |op: &Op| -> (i32, Vec<String>) {
        let (mut authority, a) = (desk.clone(), desk.clone());
        let mut ctx = Ctx {
            herdr: &desk_herdr,
            ledger: authority.ledger_mut(),
            shepherd: a.shepherd(),
            mailboxes: a.mailboxes(),
            handoffs: a.handoffs(),
            paused: a.paused(),
            locks: a.locks(),
            gates: a.gates(),
            paths: &desk_paths,
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process,
                lead: None,
                requested: None,
                requester: None,
            },
            live: |session| session.to_string(),
            backgrounded: |_, _| None,
            spawn_waiter: |_, _| Ok(()),
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: Some(&elsewhere),
            reserve: None,
        };
        let mut printed = Printed::default();
        let code = crate::broker::run(&mut ctx, None, op, &mut printed).unwrap();
        (code, printed.0)
    };
    let laptop_dir = TempDir::new().unwrap();
    let (state, config) = (
        laptop_dir.path().join("state"),
        laptop_dir.path().join("config"),
    );
    let repo = laptop_dir.path().join("app");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let url = format!("https://{}", running.addrs()[0]);
    let joined = format!("authority = {url:?}\nhost = \"laptop\"\n[repos]\nalpha = {repo:?}\n");
    std::fs::write(config.join("config.toml"), joined).unwrap();
    let key = running.fingerprint();
    let dirs = Dirs {
        state: &state,
        config: &config,
        home: laptop_dir.path(),
    };
    let laptop_herdr = crate::herdr::fake::FakeHerdr::new(&[("w1", "lap")]);
    let hosting_log = Arc::new(client(&running, "tok-laptop"));
    let cut = Arc::new(AtomicBool::new(false));
    let cutting = cut.clone();
    let laptop_paths = crate::herd::Paths::under(laptop_dir.path());
    let laptop = MembersHost {
        log: Arc::new(client(&running, "tok-laptop")),
        hosting: Arc::new(move |herd: &str, cursor: u64| {
            Box::new(CutFollow {
                log: hosting_log.clone(),
                herd: herd.into(),
                cursor,
                cut: cutting.clone(),
                follow: None,
            }) as Box<dyn Follow>
        }),
        key,
        url: &url,
        dirs,
        desk: crate::test_fakes::desk(
            EmbeddedAuthority::new(&state, Some(&config)),
            &laptop_paths,
            &laptop_herdr,
            People::Remote,
        ),
        places: Some(state.join("places")),
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        poll: Duration::from_millis(10),
    };
    let on_laptop = || {
        crate::joined::hosting(dirs, &key, &url, Members::Own)
            .and_then(|a| a.ledger().entries())
            .unwrap_or_default()
            .remove("pr-7")
    };

    let cut_laptop = |on: bool| {
        cut.store(on, std::sync::atomic::Ordering::SeqCst);
        // Wakes each follow blocked on its next frame, so it sees the cut.
        let nudge = format!(
            "test-nudge-{}",
            served.read_after("alpha", 0).unwrap().len()
        );
        served
            .append("alpha", &nudge, json!({"kind": "nudge"}))
            .unwrap();
    };
    let status_on_desk = || {
        let pauses = crate::pause::Pauses {
            store: desk.paused(),
            herds: desk.herds(),
        };
        let ledger = desk.ledger();
        let away = crate::away::read(Some(&elsewhere), ledger, None);
        let out = crate::status::status(
            &desk_herdr,
            ledger,
            &pauses,
            None,
            crate::herd_view::Options::default(),
            crate::status::Format::Text { color: false },
            None,
            &desk.watch_locks(),
            &away,
            None,
        );
        out.unwrap().stdout
    };
    let (desk_stop, laptop_stopped) = (Arc::new(AtomicBool::new(false)), AtomicBool::new(false));
    let laptop_stop = &laptop_stopped;
    std::thread::scope(|scope| {
        let stopping = desk_stop.clone();
        scope.spawn(move || desktop.run(stopping));
        let _stop_desk = StopOnDrop(&desk_stop);
        scope.spawn(move || laptop.run(laptop_stop));
        let _stop_laptop = StopOnDrop(laptop_stop);
        drive(&Pair {
            desk: &desk,
            desk_herdr: &desk_herdr,
            laptop_herdr: &laptop_herdr,
            served: &*served,
            on_desk: &on_desk,
            on_laptop: &on_laptop,
            cut_laptop: &cut_laptop,
            status_on_desk: &status_on_desk,
        });
    });
}

/// A follow of a herd's log as its host that, while `cut` is set, drops its
/// socket and fails each read, then follows on from where it stopped.
struct CutFollow {
    log: Arc<RemoteLog>,
    herd: String,
    cursor: u64,
    cut: Arc<std::sync::atomic::AtomicBool>,
    follow: Option<Follower>,
}

impl Follow for CutFollow {
    fn next(&mut self) -> Result<Followed, LogError> {
        if self.cut.load(std::sync::atomic::Ordering::SeqCst) {
            self.follow = None;
            return Err(LogError::Transport("cut".into()));
        }
        let (log, herd, cursor) = (&self.log, &self.herd, self.cursor);
        let follow = self
            .follow
            .get_or_insert_with(|| log.follow_as_host(herd, cursor));
        let next = follow.next();
        match &next {
            Ok(Followed::Event(event)) => self.cursor = event.seq,
            Ok(Followed::CaughtUp(cursor)) => self.cursor = *cursor,
            Ok(Followed::Restarted(snapshot)) => self.cursor = snapshot.cursor,
            Err(_) => {}
        }
        next
    }
}

#[test]
fn the_desktop_adds_a_member_on_a_laptop_retires_it_there_and_is_refused_one_on_an_unconnected_host()
 {
    use crate::broker::Op;

    desk_and_laptop(ADDRESSED_HERD, |pair| {
        let deadline = Instant::now() + Duration::from_secs(30);
        let added = pair.add_on_laptop(deadline);
        let on_desk_after_add = pair.on_desk_record();
        let retire = Op::Retire {
            name: "pr-7".into(),
            close: false,
            force: true,
            tab: None,
        };
        let retired = (pair.on_desk)(&retire);
        let unconnected = (pair.on_desk)(&add_on("C"));

        assert_eq!(added.0, 0, "{added:?}");
        let member = (pair.on_laptop)().expect("pr-7 is on the laptop");
        assert_eq!(member.host.as_deref(), Some("laptop"));
        assert!(
            crate::herdr::Herdr::agents(pair.laptop_herdr)
                .unwrap()
                .iter()
                .any(|a| a.name.as_deref() == Some("pr-7"))
        );
        assert_eq!(pair.desk_herdr.mutations(), 0);
        let recorded = on_desk_after_add.expect("the laptop published pr-7 to the desk");
        assert_eq!(recorded.host.as_deref(), Some("laptop"));
        assert_eq!(retired.0, 0, "{retired:?}");
        assert!(member_retired((pair.on_laptop)()), "{retired:?}");
        assert_eq!(
            unconnected,
            (2, vec!["refused: host C is not connected".to_string()])
        );
        let requests: Vec<String> = pair
            .served
            .read_after("alpha", 0)
            .unwrap()
            .into_iter()
            .filter(|e| e.body["kind"] == "request" && e.body["host"] == "laptop")
            .map(|e| e.write_id)
            .collect();
        assert!(
            !requests.is_empty() && requests.iter().all(|id| id.starts_with("desk-")),
            "{requests:?}"
        );
    });
}

#[test]
fn feed_on_the_desktop_reaps_a_merged_member_on_the_laptop_there() {
    let repo = TempDir::new().unwrap();
    let definition = ADDRESSED_HERD.replace("\"/src/app\"", &format!("{:?}", repo.path()))
        + "done = \"true\"\nmerged = \"true\"\n\
           [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 2\n";

    desk_and_laptop(&definition, |pair| {
        let deadline = Instant::now() + Duration::from_secs(30);
        let added = pair.add_on_laptop(deadline);
        assert_eq!(added.0, 0, "{added:?}");
        let feed = crate::broker::Op::Feed {
            herd: "alpha".into(),
            dry_run: false,
            ready_timeout_secs: 5,
        };
        let (code, lines) = (pair.on_desk)(&feed);
        while !member_retired(pair.on_desk_record()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(code, 0, "{lines:?}");
        assert!(lines[0].starts_with("retired pr-7"), "{lines:?}");
        let member = (pair.on_laptop)().expect("pr-7 is on the laptop");
        assert_eq!(member.outcome, Some(crate::ledger::Outcome::Merged));
        assert!(member_retired(pair.on_desk_record()));
        assert_eq!(pair.desk_herdr.mutations(), 0);
    });
}

#[test]
fn feed_on_the_desktop_waits_while_the_laptop_is_disconnected_then_runs_after_merge_once() {
    let repo = TempDir::new().unwrap();
    let definition = "after_merge = [\"echo ran >> after-merge.log\"]\n".to_string()
        + &ADDRESSED_HERD.replace("\"/src/app\"", &format!("{:?}", repo.path()))
        + "done = \"test -f merged\"\nmerged = \"test -f merged\"\n\
           [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 2\n";
    let ran = || std::fs::read_to_string(repo.path().join("after-merge.log")).ok();

    desk_and_laptop(&definition, |pair| {
        let deadline = Instant::now() + Duration::from_secs(30);
        let added = pair.add_on_laptop(deadline);
        assert_eq!(added.0, 0, "{added:?}");
        let feed = crate::broker::Op::Feed {
            herd: "alpha".into(),
            dry_run: false,
            ready_timeout_secs: 5,
        };
        (pair.cut_laptop)(true);
        host_state(pair.served, "alpha", "laptop", false);
        std::fs::write(repo.path().join("merged"), "").unwrap();

        let (code, away) = (pair.on_desk)(&feed);
        let status = (pair.status_on_desk)();
        let ran_while_away = ran();
        (pair.cut_laptop)(false);
        host_state(pair.served, "alpha", "laptop", true);
        let (_, back) = (pair.on_desk)(&feed);
        let (_, reaped) = (pair.on_desk)(&feed);
        while !member_retired(pair.on_desk_record()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(code, 0, "{away:?}");
        let waiting = |line: &str| {
            line.starts_with("waiting: after_merge for pr-7, laptop disconnected since ")
        };
        assert!(away.iter().any(|l| waiting(l)), "{away:?}");
        assert_eq!(ran_while_away, None);
        assert!(status.lines().any(|l| waiting(l.trim())), "{status}");
        let row = status.lines().find(|l| l.contains("pr-7")).unwrap();
        assert!(row.contains("on laptop, unreachable since "), "{row}");
        assert!(back.iter().any(|l| l == "after_merge pr-7: ok"), "{back:?}");
        assert!(reaped[0].starts_with("retired pr-7"), "{reaped:?}");
        assert_eq!(ran().as_deref(), Some("ran\n"));
        assert!(member_retired(pair.on_desk_record()));
        let waits = &pair.served.snapshot("alpha").unwrap().state["waiting"];
        assert_eq!(*waits, json!({}));
    });
}

fn member_retired(record: Option<AgentRecord>) -> bool {
    record.is_some_and(|r| r.retired)
}

#[test]
fn unpairing_the_serving_machines_cli_stops_its_token_and_frees_no_name() {
    let dir = TempDir::new().unwrap();
    let trust = trust(dir.path());
    let (token, revoked) = trust.pair_local("desk", SystemTime::now()).unwrap();

    trust.unpair_local().unwrap();

    assert!(!revoked);
    assert!(trust.authorize(&token).unwrap().is_none());
    assert!(trust.devices().unwrap().iter().all(|d| !d.local));
}

/// How many events `herd`'s log holds, leaving out the host states `serve`
/// publishes on its own, at times a test doesn't set.
pub(super) fn written(log: &dyn HerdLog, herd: &str) -> usize {
    let events = log.read_after(herd, 0).unwrap();
    events
        .iter()
        .filter(|e| e.body["kind"] != "host.state")
        .count()
}

/// `herd`'s `hosts` once it has `host`'s entry with `connected`, waiting up to 10s.
fn host_state(log: &dyn HerdLog, herd: &str, host: &str, connected: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = log.snapshot(herd).unwrap().state;
        if state["hosts"][host]["connected"] == connected || Instant::now() > deadline {
            return state["hosts"].clone();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The laptop's state in `alpha`'s fold once it reads as out of date, within ten seconds.
fn host_out_of_date(log: &dyn HerdLog) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let laptop = log.snapshot("alpha").unwrap().state["hosts"]["laptop"].clone();
        if laptop["out_of_date"] == true || Instant::now() > deadline {
            return laptop;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether `joined`'s fold of `herd` holds `host` connected.
fn shows_connected(joined: &crate::joined::JoinedAuthority, herd: &str, host: &str) -> bool {
    let synced = joined.states().get(herd);
    synced.is_some_and(|synced| synced.state["hosts"][host]["connected"] == true)
}

fn host_states(log: &dyn HerdLog, herd: &str) -> Vec<Value> {
    let events = log.read_after(herd, 0).unwrap();
    let states = events
        .into_iter()
        .filter(|e| e.body["kind"] == "host.state");
    states.map(|e| e.body).collect()
}

fn member_on(herd: &str, name: &str, host: &str, retired: bool) -> Value {
    let mut record = hosted_member(name, Some(host));
    record["herd"] = json!(herd);
    record["retired"] = json!(retired);
    json!({"kind": "ledger.member_set", "member": name, "record": record})
}

#[test]
fn a_hosts_connection_is_published_to_each_herd_with_an_unretired_member_on_it() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    log.append(
        "alpha",
        "authority:adopt-1",
        member_on("alpha", "lh-1", "laptop", false),
    )
    .unwrap();
    log.append(
        "beta",
        "authority:adopt-1",
        member_on("beta", "lh-2", "laptop", true),
    )
    .unwrap();
    log.append(
        "gamma",
        "authority:adopt-1",
        member_on("gamma", "lh-3", "desk", false),
    )
    .unwrap();
    let running = serve_with_token(dir.path(), log.clone(), TOKEN);
    let laptop = client(&running, TOKEN);

    let before = SystemTime::now();
    let mut hosting = laptop.follow_as_host("alpha", 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    let connected = host_state(&*log, "alpha", "laptop", true);
    hosting.drop_connection();
    drop(hosting);
    let gone = host_state(&*log, "alpha", "laptop", false);

    assert_eq!(connected["laptop"]["connected"], true, "{connected}");
    assert_eq!(gone["laptop"]["connected"], false, "{gone}");
    let since = |hosts: &Value| {
        let text = hosts["laptop"]["since"].as_str().unwrap().to_string();
        humantime::parse_rfc3339(&text).unwrap()
    };
    assert!(since(&connected) >= before - Duration::from_secs(1));
    assert!(since(&gone) >= since(&connected));
    let published: Vec<Value> = host_states(&*log, "alpha")
        .iter()
        .map(|body| body["connected"].clone())
        .collect();
    assert!(
        published.ends_with(&[json!(true), json!(false)]),
        "{published:?}"
    );
    assert_eq!(host_states(&*log, "beta"), Vec::<Value>::new());
    assert_eq!(host_states(&*log, "gamma"), Vec::<Value>::new());
}

#[test]
fn a_host_the_log_says_went_before_serve_started_keeps_when_it_went() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    log.append(
        "alpha",
        "authority:adopt-1",
        member_on("alpha", "lh-1", "laptop", false),
    )
    .unwrap();
    let went = json!({"kind": "host.state", "host": "laptop", "connected": false, "since": "2026-12-01T00:00:00Z"});
    log.append("alpha", "authority:host-2", went).unwrap();
    // The publisher passes herds in order, so zeta's state means alpha's pass is done.
    log.append(
        "zeta",
        "authority:adopt-1",
        member_on("zeta", "lh-2", "laptop", false),
    )
    .unwrap();

    let _running = serve_with_token(dir.path(), log.clone(), TOKEN);
    host_state(&*log, "zeta", "laptop", false);

    let hosts = log.snapshot("alpha").unwrap().state["hosts"].clone();
    assert_eq!(hosts["laptop"]["since"], "2026-12-01T00:00:00Z", "{hosts}");
    assert_eq!(host_states(&*log, "alpha").len(), 1);
}

#[test]
fn a_host_that_reconnects_is_published_with_when_it_did_though_the_log_says_connected() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    log.append(
        "alpha",
        "authority:adopt-1",
        member_on("alpha", "lh-1", "laptop", false),
    )
    .unwrap();
    let was = json!({"kind": "host.state", "host": "laptop", "connected": true, "since": "2026-12-01T00:00:00Z"});
    log.append("alpha", "authority:host-2", was).unwrap();
    let running = serve_with_token(dir.path(), log.clone(), TOKEN);
    let laptop = client(&running, TOKEN);

    let mut hosting = laptop.follow_as_host("alpha", 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    let deadline = Instant::now() + Duration::from_secs(10);
    let hosts = loop {
        let hosts = log.snapshot("alpha").unwrap().state["hosts"].clone();
        let fresh = hosts["laptop"]["connected"] == true
            && hosts["laptop"]["since"] != "2026-12-01T00:00:00Z";
        if fresh || Instant::now() > deadline {
            break hosts;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    assert_eq!(hosts["laptop"]["connected"], true, "{hosts}");
    assert_ne!(hosts["laptop"]["since"], "2026-12-01T00:00:00Z", "{hosts}");
}

#[test]
fn a_host_the_log_says_is_connected_but_isnt_since_serve_started_is_published_disconnected() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("config.toml"), "host = \"desk\"\n").unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    log.append(
        "alpha",
        "authority:adopt-1",
        member_on("alpha", "lh-1", "laptop", false),
    )
    .unwrap();
    let was = json!({"kind": "host.state", "host": "laptop", "connected": true, "since": "2026-12-01T00:00:00Z"});
    log.append("alpha", "authority:host-2", was).unwrap();

    let _running = serve_with_token(dir.path(), log.clone(), TOKEN);
    let hosts = host_state(&*log, "alpha", "laptop", false);

    assert_eq!(hosts["laptop"]["connected"], false, "{hosts}");
    assert_ne!(hosts["laptop"]["since"], "2026-12-01T00:00:00Z");
}

/// Runs a feed of herd `alpha` on the machine whose stores are `authority`,
/// reserving through `reserve`, as `lead`'s broker runs it when one is
/// named; with what it printed.
fn feed_on(
    authority: &crate::authority::EmbeddedAuthority,
    herdr: &crate::herdr::fake::FakeHerdr,
    reserve: &dyn crate::feed::Reserve,
    lead: Option<&str>,
) -> (i32, Vec<String>) {
    use crate::authority::Authority;

    let paths = crate::herd::Paths::of(authority).unwrap();
    let prs = crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
    let pid = std::process::id();
    let process = crate::ledger::Process {
        pid,
        start: crate::process::Procs::start(&crate::process::ProcFs, pid).unwrap(),
    };
    let (mut stores, a) = (authority.clone(), authority.clone());
    let mut ctx = crate::broker::Ctx {
        herdr,
        ledger: stores.ledger_mut(),
        shepherd: a.shepherd(),
        mailboxes: a.mailboxes(),
        handoffs: a.handoffs(),
        paused: a.paused(),
        locks: a.locks(),
        gates: a.gates(),
        paths: &paths,
        procs: &crate::process::ProcFs,
        claude_dir: None,
        caller: crate::broker::Caller {
            pane: None,
            socket: None,
            lineage: vec![],
            workspace: None,
            process,
            lead: lead.map(|name| crate::feed::ForLead {
                name: name.into(),
                herd: "alpha".into(),
                elsewhere: false,
            }),
            requested: None,
            requester: None,
        },
        live: |session| session.to_string(),
        backgrounded: |_, _| None,
        spawn_waiter: |_, _| Ok(()),
        prs: &prs,
        lfs: &crate::lfs_lock::GitLfs,
        elsewhere: None,
        reserve: Some(reserve),
    };
    let feed = crate::broker::Op::Feed {
        herd: "alpha".into(),
        dry_run: false,
        ready_timeout_secs: 5,
    };
    let mut printed = Printed::default();
    let code = crate::broker::run(&mut ctx, None, &feed, &mut printed).unwrap();
    (code, printed.0)
}

/// A desk serving herd `alpha` and a laptop joined to it, each with its own
/// herdr, reserving through the desk's runner. The laptop's stores and
/// reserver are the ones its `config.toml` and synced fold give its CLI.
struct TwoDevices {
    desk: crate::authority::EmbeddedAuthority,
    laptop_dir: TempDir,
    desk_herdr: crate::herdr::fake::FakeHerdr,
    laptop_herdr: crate::herdr::fake::FakeHerdr,
    through_loopback: crate::addressed::Addressed,
    through_pairing: crate::addressed::Addressed,
    log: Arc<dyn HerdLog>,
}

impl TwoDevices {
    fn feed_desk(&self, lead: Option<&str>) -> (i32, Vec<String>) {
        feed_on(&self.desk, &self.desk_herdr, &self.through_loopback, lead)
    }

    fn feed_laptop(&self, lead: Option<&str>) -> (i32, Vec<String>) {
        feed_on(
            &self.laptop(),
            &self.laptop_herdr,
            &self.through_pairing,
            lead,
        )
    }

    /// The laptop's stores over the fold of `alpha`, synced once the desk's
    /// runner has published the herd and what `desk` records of its members.
    fn laptop(&self) -> crate::authority::EmbeddedAuthority {
        use crate::authority::Authority;
        use crate::joined::{Dirs, JoinedAuthority, Members};

        let root = self.laptop_dir.path();
        let pairing = super::joined(root).unwrap();
        let on_desk = self.desk.ledger().entries().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut fold = JoinedAuthority::new(Arc::new(pairing.log), root, &pairing.key);
        loop {
            fold.sync().unwrap();
            let synced = fold.states().get("alpha").is_some_and(|alpha| {
                let members = &alpha.state["ledger"];
                alpha.state["herd"]["definition"].is_string()
                    && on_desk.keys().all(|name| !members[name].is_null())
            });
            if synced {
                break;
            }
            assert!(Instant::now() < deadline, "the desk never published alpha");
            std::thread::sleep(Duration::from_millis(10));
        }
        let dirs = Dirs {
            state: root,
            config: root,
            home: root,
        };
        crate::joined::hosting(dirs, &pairing.key, &pairing.url, Members::Every).unwrap()
    }

    /// Records `lead` of herd `alpha` on the machine whose stores are
    /// `authority`, with its launch record, as `loopherd lead` starts one.
    fn launch(authority: &crate::authority::EmbeddedAuthority, lead: &str) {
        use crate::authority::Authority;

        let paths = crate::herd::Paths::of(authority).unwrap();
        let kept = crate::sandbox::Lead {
            herd: "alpha".into(),
            args: vec![],
            path: None,
        };
        let no_sandbox = || {
            Err(crate::sandbox::Unavailable {
                why: "none here".into(),
                fix: "none".into(),
            })
        };
        crate::sandbox::prepare(&paths, lead, &kept, no_sandbox).unwrap();
        let record: AgentRecord = serde_json::from_value(json!({
            "name": lead, "pane_id": "w1:p-lead", "session_id": null, "repo": "/src/app",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T09:00:00Z", "herd": "alpha", "role": "lead",
        }))
        .unwrap();
        authority.clone().ledger_mut().record(record).unwrap();
    }

    /// The members started in either herdr, sorted.
    fn started(&self) -> Vec<String> {
        let mut started: Vec<String> = [&self.laptop_herdr, &self.desk_herdr]
            .into_iter()
            .flat_map(|herdr| crate::herdr::Herdr::agents(herdr).unwrap())
            .filter_map(|agent| agent.name)
            .collect();
        started.sort();
        started
    }
}

/// Herd `alpha`'s file, its queue printing `source` into template `pr`,
/// which names each member `pr-<number>`.
fn queue_herd(repo: &Path, source: &str, max: u32) -> String {
    format!(
        "repo = {repo:?}\nworkspace = \"app\"\n\
         [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
         [queue]\ntemplate = \"pr\"\nsource = {source:?}\nmax = {max}\n"
    )
}

/// Runs `drive` on a desk serving herd `alpha`, defined by `definition`, and
/// a laptop joined to it whose `config.toml` ends with `laptop_config`, while the
/// desk's runner answers; with the host each reservation logged names.
fn two_devices(
    definition: &str,
    laptop_config: &str,
    drive: impl FnOnce(&mut TwoDevices),
) -> Vec<Value> {
    two_devices_after(definition, laptop_config, |_| {}, drive)
}

/// As [`two_devices`], running `before_serve` on the desk before its `serve` starts.
fn two_devices_after(
    definition: &str,
    laptop_config: &str,
    before_serve: impl FnOnce(&crate::addressed::Addressed),
    drive: impl FnOnce(&mut TwoDevices),
) -> Vec<Value> {
    use std::sync::atomic::AtomicBool;

    use crate::addressed::Addressed;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herdr::fake::FakeHerdr;
    use crate::host_loop::HostLoop;
    use crate::host_loop::requests::{Desk, People, Writer};

    let desk_dir = TempDir::new().unwrap();
    let config = "host = \"desk\"\nshared_on = \"serve\"\n[shared]\nalpha = true\n";
    std::fs::write(desk_dir.path().join("config.toml"), config).unwrap();
    let desk = EmbeddedAuthority::at(desk_dir.path());
    desk.herds()
        .create("alpha", definition, &[], &|| Ok(()))
        .unwrap();
    let through_loopback = Addressed::serving(
        desk_dir.path().to_path_buf(),
        super::log_dir(desk_dir.path()),
        "desk".into(),
    );
    before_serve(&through_loopback);
    let served: Arc<dyn HerdLog> = Arc::new(
        JournaledLog::open(&super::log_dir(desk_dir.path()), crate::herd_state::fold).unwrap(),
    );
    write_devices(desk_dir.path(), &[("laptop", "tok-laptop")]);
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: desk_dir.path().join("authority"),
        log: served.clone(),
        request_timeout: super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(|_| Ok(false)),
    })
    .unwrap();
    let laptop_dir = TempDir::new().unwrap();
    let url = format!("https://{}", running.addrs()[0]);
    let pin = super::hex(&running.fingerprint());
    let pairing = json!({"url": url, "device": "laptop", "token": "tok-laptop", "pin": pin});
    std::fs::create_dir(laptop_dir.path().join("authority")).unwrap();
    std::fs::write(
        laptop_dir.path().join("authority/client.json"),
        pairing.to_string(),
    )
    .unwrap();
    std::fs::write(
        laptop_dir.path().join("config.toml"),
        format!("authority = {url:?}\nhost = \"laptop\"\n{laptop_config}"),
    )
    .unwrap();
    let through_pairing = Addressed::joined(laptop_dir.path().to_path_buf(), "laptop".into());
    let mut devices = TwoDevices {
        desk: desk.clone(),
        laptop_dir,
        desk_herdr: FakeHerdr::new(&[("w1", "app")]),
        laptop_herdr: FakeHerdr::new(&[("w1", "app")]),
        through_loopback,
        through_pairing,
        log: served.clone(),
    };
    let desk_paths = crate::herd::Paths::under(desk_dir.path());
    let prs = crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
    let pid = std::process::id();
    let runner_herdr = FakeHerdr::new(&[("w1", "app")]);
    let runner = HostLoop {
        log: &*served,
        hosting: None,
        label: Writer::Authority,
        desk: Desk {
            authority: desk,
            paths: &desk_paths,
            herdr: &runner_herdr,
            procs: &crate::process::ProcFs,
            process: crate::ledger::Process {
                pid,
                start: crate::process::Procs::start(&crate::process::ProcFs, pid).unwrap(),
            },
            claude_dir: None,
            live: |session| session.to_string(),
            backgrounded: |_, _| None,
            spawn_waiter: |_, _| Ok(()),
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            people: People::Local,
            notify: |_, _, _| {},
        },
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        places: None,
        request_poll: Duration::from_millis(10),
        sharing: None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let stopping = stop.clone();
        scope.spawn(move || runner.run(stopping));
        let _stop = StopOnDrop(&stop);
        drive(&mut devices);
    });
    served
        .read_after("alpha", 0)
        .unwrap()
        .into_iter()
        .filter(|e| e.body["kind"] == "reservation")
        .map(|e| e.body["host"].clone())
        .collect()
}

#[test]
fn two_feeds_from_two_devices_for_the_same_card_start_one_member() {
    let repo = TempDir::new().unwrap();
    let definition = queue_herd(repo.path(), "echo 7", 2);
    let mut fed = vec![];

    let reservations = two_devices(&definition, "", |devices| {
        fed.push(devices.feed_laptop(None));
        fed.push(devices.feed_desk(None));
        assert_eq!(devices.started(), ["pr-7"]);
    });

    let (on_laptop, on_desk) = (&fed[0], &fed[1]);
    assert_eq!(on_laptop.0, 0, "{on_laptop:?}");
    assert_eq!(on_laptop.1[0], "added pr-7", "{on_laptop:?}");
    assert_eq!(on_desk.0, 0, "{on_desk:?}");
    assert_eq!(
        on_desk.1[0], "skipped pr-7: reserved by laptop",
        "{on_desk:?}"
    );
    assert_eq!(reservations, [json!("laptop")]);
}

#[test]
fn a_desk_lead_and_a_laptop_lead_feeding_one_queue_of_three_cards_start_each_once() {
    let repo = TempDir::new().unwrap();
    let definition = queue_herd(repo.path(), "printf '1\\n2\\n3\\n'", 2)
        + "[lead]\nprompt = \"lead\"\nsandbox = \"prefer\"\n";
    let laptop_config = "[max]\nalpha = 1\n";
    let mut fed = vec![];

    let reservations = two_devices(&definition, laptop_config, |devices| {
        TwoDevices::launch(&devices.laptop(), "lead-alpha-laptop");
        TwoDevices::launch(&devices.desk, "lead-alpha");
        fed.push(devices.feed_laptop(Some("lead-alpha-laptop")));
        fed.push(devices.feed_desk(Some("lead-alpha")));
        fed.push(devices.feed_laptop(Some("lead-alpha-laptop")));
        assert_eq!(devices.started(), ["pr-1", "pr-2", "pr-3"], "{fed:?}");
        let own = devices.laptop().ledger().entries().unwrap();
        let hosts: Vec<_> = (own.values())
            .map(|r| (&*r.name, r.host.as_deref()))
            .filter(|(_, host)| *host == Some("laptop"))
            .collect();
        assert_eq!(
            hosts,
            [
                ("lead-alpha-laptop", Some("laptop")),
                ("pr-1", Some("laptop"))
            ]
        );
    });

    assert_eq!(
        fed[0],
        (
            0,
            vec![
                "added pr-1".to_string(),
                "skipped: no slot pr-2".into(),
                "skipped: no slot pr-3".into(),
                "alpha: 0 retired, 1 added, 2 skipped, 0 errors".into(),
            ]
        )
    );
    assert_eq!(
        fed[1],
        (
            0,
            vec![
                "skipped pr-1: reserved by laptop".to_string(),
                "added pr-2".into(),
                "added pr-3".into(),
                "alpha: 0 retired, 2 added, 1 skipped, 0 errors".into(),
            ]
        )
    );
    // Each host reaps its own members, so the desk's get no "left" line here.
    assert_eq!(
        fed[2],
        (
            0,
            vec![
                "skipped: exists pr-1".to_string(),
                "skipped: exists pr-2".into(),
                "skipped: exists pr-3".into(),
                "alpha: 0 retired, 0 added, 3 skipped, 0 errors".into(),
            ]
        )
    );
    assert_eq!(
        reservations,
        [json!("laptop"), json!("desk"), json!("desk")]
    );
}

#[test]
fn a_serve_started_after_the_desk_reserved_without_it_refuses_the_laptop_that_name() {
    let repo = TempDir::new().unwrap();
    let definition = queue_herd(repo.path(), "echo 7", 2);
    let mut fed = (0, vec![]);

    let reservations = two_devices_after(
        &definition,
        "",
        |desk| {
            let answer = crate::feed::Reserve::reserve(desk, "alpha", "pr-7", "7").unwrap();
            assert_eq!(answer.1, crate::feed::CheckedBy::OwnLog);
        },
        |devices| fed = devices.feed_laptop(None),
    );

    assert_eq!(fed.0, 0, "{fed:?}");
    assert_eq!(fed.1[0], "skipped pr-7: reserved by desk", "{fed:?}");
    assert_eq!(reservations, [json!("desk")]);
}

#[test]
fn a_name_the_laptop_reserved_and_never_started_is_fed_once_either_machine_clears_it() {
    use crate::broker::{Clearing, Elsewhere};

    let repo = TempDir::new().unwrap();
    let definition = queue_herd(repo.path(), "echo 7", 2);
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(48 * 60 * 60);
    let at = humantime::format_rfc3339_seconds(long_ago).to_string();
    let reservation = json!({
        "kind": "reservation", "member": "pr-7", "card": "7", "host": "laptop", "at": at,
    });

    for from_laptop in [false, true] {
        two_devices(&definition, "", |devices| {
            let old = reservation.clone();
            devices.log.append("alpha", "w-old", old).unwrap();

            let stuck = devices.feed_desk(None);
            let clearing = match from_laptop {
                true => &devices.through_pairing,
                false => &devices.through_loopback,
            };
            let found = clearing.clear_reservations("pr-7").unwrap();
            let freed = devices.feed_desk(None);

            let skipped = format!("skipped pr-7: reserved by laptop since {at} with no member");
            assert!(stuck.1[0].starts_with(&skipped), "{stuck:?}");
            assert!(stuck.1[0].ends_with("`loopherd release pr-7`"), "{stuck:?}");
            assert_eq!(found[0].clearing, Clearing::Cleared, "{found:?}");
            assert_eq!(freed.1[0], "added pr-7", "{freed:?}");
        });
    }
}

#[test]
fn a_laptop_whose_clock_is_40_minutes_off_leaves_a_reservation_the_desk_just_made() {
    use std::time::SystemTime;

    use crate::broker::{Clearing, Elsewhere};

    const MINUTE: Duration = Duration::from_secs(60);
    let repo = TempDir::new().unwrap();
    let definition = queue_herd(repo.path(), "echo 7", 2);
    let fast: fn() -> SystemTime = || SystemTime::now() + 40 * MINUTE;
    let slow: fn() -> SystemTime = || SystemTime::now() - 40 * MINUTE;

    for (clock, age, cleared) in [
        (fast, Duration::ZERO, false),
        (slow, Duration::ZERO, false),
        (fast, 31 * MINUTE, true),
    ] {
        two_devices(&definition, "", |devices| {
            devices.through_pairing.set_clock(clock);
            let at = humantime::format_rfc3339_seconds(SystemTime::now() - age).to_string();
            let reservation = json!({
                "kind": "reservation", "member": "pr-7", "card": "7", "host": "desk", "at": at,
            });
            devices.log.append("alpha", "w-1", reservation).unwrap();

            let found = devices.through_pairing.clear_reservations("pr-7").unwrap();

            let was_cleared = found[0].clearing == Clearing::Cleared;
            assert_eq!(was_cleared, cleared, "{age:?} {found:?}");
        });
    }
}

#[test]
fn a_starting_serve_waits_for_a_feed_to_let_go_of_the_log() {
    let dir = TempDir::new().unwrap();
    let feeding = JournaledLog::open(dir.path(), bodies).unwrap();
    assert!(super::is_served(dir.path()).unwrap());

    let opened = std::thread::scope(|scope| {
        let serve = scope.spawn(|| {
            JournaledLog::open_within(dir.path(), bodies, Duration::from_secs(30)).map(drop)
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!serve.is_finished());
        drop(feeding);
        serve.join().unwrap()
    });

    opened.unwrap();
    assert!(!super::is_served(dir.path()).unwrap());
    assert!(!super::is_served(&dir.path().join("never-served")).unwrap());
}

#[cfg(unix)]
#[test]
fn a_log_dir_that_cant_be_written_still_says_whether_it_is_served() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let mode =
        |mode| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    let serving = JournaledLog::open(dir.path(), bodies).unwrap();
    mode(0o555);

    let up = super::is_served(dir.path());
    drop(serving);
    let down = super::is_served(dir.path());
    mode(0o755);

    assert!(up.unwrap());
    assert!(!down.unwrap());
}

#[test]
fn a_running_serves_error_fails_the_desks_reserve_instead_of_checking_its_own_log() {
    let repo = TempDir::new().unwrap();
    let definition = queue_herd(repo.path(), "echo 7", 2);

    let reservations = two_devices(&definition, "", |devices| {
        let desk = &devices.through_loopback;
        let answer = crate::feed::Reserve::reserve(desk, "alpha", "Not A Name", "7");
        assert!(answer.is_err(), "{answer:?}");
    });

    assert!(reservations.is_empty(), "{reservations:?}");
}

/// Follows `herd` as `host`'s device, once the authority has taken it as connected.
fn hosting(host: &RemoteLog, herd: &str) -> Follower {
    let mut hosting = host.follow_as_host(herd, 0);
    while !matches!(hosting.next(), Ok(Followed::CaughtUp(_))) {}
    hosting
}

/// `serve` on `desk`, whose log holds herd `alpha` as device `laptop` publishes
/// it and herd `beta` as `serve` does.
fn served_with_a_laptops_herd(dir: &Path) -> (Arc<dyn HerdLog>, Running) {
    std::fs::write(dir.join("config.toml"), "host = \"desk\"\n").unwrap();
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let running = serve_with_token(dir, log.clone(), TOKEN);
    write_devices(dir, &[("laptop", TOKEN), ("phone", "tok-phone")]);
    let defined = json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
    for (herd, write_id) in [("alpha", "laptop-adopt-1"), ("beta", "authority:adopt-1")] {
        log.append(herd, write_id, defined.clone()).unwrap();
    }
    (log, running)
}

#[test]
fn an_unaddressed_request_is_refused_while_its_herds_publisher_is_away_and_taken_once_it_is_back() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_with_a_laptops_herd(dir.path());
    let phone = client(&running, "tok-phone");
    let resume = || json!({"kind": "request", "verb": "resume"});

    let away = phone.append("alpha", "phone-1", resume());
    let on_the_desk = phone.append("beta", "phone-1", resume());
    let mut follow = hosting(&client(&running, TOKEN), "alpha");
    let back = phone.append("alpha", "phone-1", resume());
    follow.drop_connection();
    drop(follow);
    host_state(&*log, "alpha", "laptop", false);
    let retried = phone.append("alpha", "phone-1", resume());
    let away_again = phone.append("alpha", "phone-2", resume());

    let refused = Err(LogError::HostNotConnected("laptop".into()));
    assert_eq!(away, refused);
    assert!(on_the_desk.is_ok(), "{on_the_desk:?}");
    let Ok(Appended::New(seq)) = back else {
        panic!("{back:?}");
    };
    assert_eq!(retried, Ok(Appended::Duplicate(seq)));
    assert_eq!(away_again, refused);
}

#[test]
fn a_shepherds_reply_to_an_away_laptops_herd_is_refused_and_never_logged() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_with_a_laptops_herd(dir.path());
    let phone = client(&running, "tok-phone");
    let reply = json!({
        "kind": "request", "verb": "shepherd_reply", "seq": 1, "shepherd": "shepherd", "text": "done",
    });

    let away = phone.append("alpha", "phone-1", reply);

    assert_eq!(away, Err(LogError::HostNotConnected("laptop".into())));
    let events = log.read_after("alpha", 0).unwrap();
    assert!(events.iter().all(|e| e.write_id != "phone-1"), "{events:?}");
}

#[test]
fn a_herds_publisher_has_its_connection_published_there_though_no_record_names_it() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_with_a_laptops_herd(dir.path());

    let before = host_state(&*log, "alpha", "laptop", false);
    let follow = hosting(&client(&running, TOKEN), "alpha");
    let while_hosting = host_state(&*log, "alpha", "laptop", true);
    drop(follow);
    let after = host_state(&*log, "alpha", "laptop", false);

    let connected = |hosts: &Value| hosts["laptop"]["connected"].clone();
    assert_eq!(connected(&before), false, "{before}");
    assert_eq!(connected(&while_hosting), true, "{while_hosting}");
    assert_eq!(connected(&after), false, "{after}");
    assert_eq!(host_states(&*log, "beta"), Vec::<Value>::new());
}

#[test]
fn a_laptop_that_publishes_its_herd_but_never_follows_it_reads_as_out_of_date_until_it_does() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_with_a_laptops_herd(dir.path());
    let (laptop, phone) = (client(&running, TOKEN), client(&running, "tok-phone"));
    let resume = || json!({"kind": "request", "verb": "resume"});
    let paused = json!({"kind": "paused.set", "since": "T1", "reason": null});
    let away = host_state(&*log, "alpha", "laptop", false);
    let a_while_ago = SystemTime::now() - Duration::from_secs(60 * 60);
    let hosts = &running.shared.hosts;
    hosts.published("laptop", "alpha", a_while_ago);

    let silent = phone.append("alpha", "phone-1", resume());
    laptop.append("alpha", "laptop-sync-2", paused).unwrap();
    let publishing = phone.append("alpha", "phone-1", resume());
    let outdated = host_out_of_date(&*log);
    let _follow = hosting(&laptop, "alpha");
    let updated = phone.append("alpha", "phone-1", resume());
    let connected = host_state(&*log, "alpha", "laptop", true);

    assert_eq!(silent, Err(LogError::HostNotConnected("laptop".into())));
    assert_eq!(publishing, Err(LogError::HostOutOfDate("laptop".into())));
    assert_eq!(outdated["connected"], false, "{outdated}");
    assert_eq!(outdated["out_of_date"], true, "{outdated}");
    assert_eq!(outdated["since"], away["laptop"]["since"]);
    assert!(updated.is_ok(), "{updated:?}");
    assert!(connected["laptop"]["out_of_date"].is_null(), "{connected}");
}

#[test]
fn a_host_reads_as_out_of_date_once_it_goes_on_publishing_a_herd_it_never_followed() {
    let hosts = super::socket::Hosts::new(Some("desk".into()), Box::new(|_| Ok(false)));
    let start = SystemTime::now();
    let published = |secs| {
        hosts.published("laptop", "alpha", start + Duration::from_secs(secs));
        hosts.out_of_date("laptop", "alpha")
    };

    let just_started = published(0);
    let before_it_should_follow = published(5);
    let once_it_should_follow = published(40);
    let another_herd = hosts.out_of_date("laptop", "beta");

    assert!(!just_started);
    assert!(!before_it_should_follow);
    assert!(once_it_should_follow);
    assert!(!another_herd);
}

#[test]
fn an_out_of_date_hosts_quiet_spell_writes_no_host_state() {
    let log = InProcessLog::new(crate::herd_state::fold);
    let defined = json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
    log.append("alpha", "laptop-adopt-1", defined).unwrap();
    let hosts = super::socket::Hosts::new(Some("desk".into()), Box::new(|_| Ok(false)));
    let now = SystemTime::now();
    let published_mins_ago =
        |mins: u64| hosts.published("laptop", "alpha", now - Duration::from_secs(mins * 60));
    let publish = || super::host_states::publish(&log, &hosts, now);

    published_mins_ago(120);
    published_mins_ago(0);
    let mut failed = publish();
    let flagged = host_states(&log, "alpha");
    // As if an hour had passed since its last event.
    published_mins_ago(60);
    failed.extend(publish());
    published_mins_ago(0);
    failed.extend(publish());

    assert_eq!(failed, Vec::<String>::new());
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(flagged[0]["out_of_date"], true, "{flagged:?}");
    assert_eq!(host_states(&log, "alpha"), flagged);
}

#[test]
fn a_laptop_that_followed_its_herd_and_dropped_is_away_not_out_of_date() {
    let dir = TempDir::new().unwrap();
    let (log, running) = served_with_a_laptops_herd(dir.path());
    let phone = client(&running, "tok-phone");
    let hosts = &running.shared.hosts;
    let now = SystemTime::now();
    hosts.published("laptop", "alpha", now - Duration::from_secs(60));
    hosts.published("laptop", "alpha", now);

    let follow = hosting(&client(&running, TOKEN), "alpha");
    host_state(&*log, "alpha", "laptop", true);
    drop(follow);
    host_state(&*log, "alpha", "laptop", false);
    let refused = phone.append(
        "alpha",
        "phone-1",
        json!({"kind": "request", "verb": "resume"}),
    );

    assert_eq!(refused, Err(LogError::HostNotConnected("laptop".into())));
}

#[test]
fn a_feed_sent_to_an_away_laptops_herd_is_refused_and_runs_once_when_sent_again_after_it_is_back() {
    use std::sync::atomic::AtomicBool;

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herd::Paths;
    use crate::herdr::fake::{FakeHerdr, FakeSubscriber};
    use crate::host_loop::HostLoop;
    use crate::host_loop::requests::{People, Request, Writer, send};

    let dir = TempDir::new().unwrap();
    let (log, running) = served_with_a_laptops_herd(dir.path());
    let laptop_dir = TempDir::new().unwrap();
    let repo = laptop_dir.path().join("app");
    std::fs::create_dir(&repo).unwrap();
    let stores = EmbeddedAuthority::at(laptop_dir.path());
    let definition = queue_herd(&repo, "echo ran >> runs", 1);
    stores
        .herds()
        .create("alpha", &definition, &[], &|| Ok(()))
        .unwrap();
    // With a lead, only feed runs its source, not the host's check of its loop.
    let mut lead: crate::ledger::AgentRecord = serde_json::from_value(json!({
        "name": "lead-alpha", "pane_id": "w1:p1", "session_id": null, "repo": repo,
        "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
        "created": "2026-12-17T00:00:00Z", "herd": "alpha",
    }))
    .unwrap();
    lead.role = Some(crate::ledger::Role::Lead);
    let mut stores = stores;
    stores.ledger_mut().record(lead).unwrap();
    let paths = Paths::under(laptop_dir.path());
    let herdr = FakeHerdr::new(&[("w1", "lap")]);
    let (laptop, phone) = (client(&running, TOKEN), client(&running, "tok-phone"));
    let host = HostLoop {
        log: &laptop,
        hosting: Some(follows_as_host(&laptop)),
        label: Writer::Device("laptop".into()),
        desk: crate::test_fakes::desk(stores, &paths, &herdr, People::Remote),
        watch: crate::tui::watcher::watch(FakeSubscriber::default()),
        places: None,
        request_poll: Duration::from_millis(10),
        sharing: None,
    };
    let feed = || {
        let follow =
            |herd: &str, cursor: u64| Box::new(phone.follow(herd, cursor)) as Box<dyn Follow>;
        let feed = Request::Feed {
            dry_run: false,
            ready_timeout: 5,
        };
        send(
            &phone,
            &follow,
            "alpha",
            "phone-1",
            &feed,
            None,
            Duration::from_secs(20),
        )
        .unwrap()
    };

    let away = feed();
    let runs = || std::fs::read_to_string(repo.join("runs")).unwrap_or_default();
    let ran_while_away = runs();
    let stop = Arc::new(AtomicBool::new(false));
    let back = std::thread::scope(|scope| {
        let _stopping = StopOnDrop(&stop);
        let stopping = stop.clone();
        scope.spawn(move || host.run(stopping));
        host_state(&*log, "alpha", "laptop", true);
        feed()
    });

    assert_eq!(
        (away.code, away.message.as_str(), away.unreached),
        (2, "refused: host laptop is not connected", true)
    );
    assert_eq!(ran_while_away, "");
    assert_eq!(back.code, 0, "{}", back.message);
    assert_eq!(runs().trim(), "ran");
    assert_eq!(answers(&*log), [Some(0)]);
}

#[test]
fn joining_another_url_from_the_old_form_names_the_herds_no_longer_published() {
    let dir = TempDir::new().unwrap();
    let (_log, running) = served_log(dir.path());
    for reachable in [true, false] {
        let old_dir = TempDir::new().unwrap();
        let old_log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(crate::herd_state::fold));
        let old = serve_with_token(old_dir.path(), old_log.clone(), TOKEN);
        let old_url = format!("https://{}", old.addrs()[0]);
        let laptop = TempDir::new().unwrap();
        for herd in ["alpha", "beta"] {
            define_herd(laptop.path(), herd);
        }
        let _ = trust(dir.path()).revoke("laptop-2");
        let (joined, _) = joining(&old, laptop.path(), &[], &typed_code(&old_dir));
        joined.unwrap();
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        old_log
            .append("alpha", "laptop-2-adopt-1", defined)
            .unwrap();
        let config = laptop.path().join("config.toml");
        let old_form = format!("host = \"laptop-2\"\n[authority]\nurl = \"{old_url}\"\n");
        std::fs::write(&config, old_form).unwrap();
        if !reachable {
            trust(old_dir.path()).revoke("laptop-2").unwrap();
        }

        let (joined, said) = joining(&running, laptop.path(), &[], &typed_code(&dir));

        joined.unwrap();
        let named = match reachable {
            true => format!("no longer publishes alpha to {old_url}"),
            false => format!("whether it published alpha, beta to {old_url}"),
        };
        assert!(said.contains(&named), "{said}");
        assert_eq!(said.contains("beta"), !reachable, "{said}");
    }
}
