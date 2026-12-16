use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::devices::token_sha256;
use super::{Config, Identity, JournaledLog, RemoteLog, Running, start};
use crate::herd_log::{
    Appended, Event, Fold, HerdLog, InProcessLog, LogError, Snapshot, bodies, herd_log_conformance,
};
use crate::platform;

const TOKEN: &str = "tok-laptop-0123456789";

herd_log_conformance!(served);

/// A log reached only through a pinned TLS socket; compaction goes to the served log, which the socket doesn't carry.
struct Placement {
    remote: RemoteLog,
    served: Arc<dyn HerdLog>,
    _running: Running,
    _dir: TempDir,
}

impl HerdLog for Placement {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        self.remote.append(herd, write_id, body)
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
    let remote = RemoteLog::new(running.addrs()[0], running.fingerprint(), TOKEN).unwrap();
    Box::new(Placement {
        remote,
        served,
        _running: running,
        _dir: dir,
    })
}

fn serve_with_token(dir: &Path, log: Arc<dyn HerdLog>, token: &str) -> Running {
    write_devices(dir, &[("laptop", token)]);
    start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        identity_dir: dir.join("authority"),
        devices: dir.join("authority").join("devices.json"),
        log,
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

fn client(running: &Running, token: &str) -> RemoteLog {
    RemoteLog::new(running.addrs()[0], running.fingerprint(), token).unwrap()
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

#[test]
fn a_herd_named_like_a_held_one_in_another_case_is_refused_even_after_a_restart() {
    let dir = TempDir::new().unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(log.append("web", "w1", json!(1)), Ok(Appended::New(1)));
    assert_eq!(
        log.append("Web", "w1", json!(2)),
        Err(LogError::BadHerdName("Web".into()))
    );
    assert_eq!(log.herds().unwrap(), vec!["web".to_string()]);
    drop(log);
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(
        log.compact("Web", 0),
        Err(LogError::BadHerdName("Web".into()))
    );
    assert_eq!(log.append("web", "w2", json!(3)), Ok(Appended::New(2)));
}

#[test]
fn a_second_authority_on_the_same_dir_is_refused() {
    let dir = TempDir::new().unwrap();
    let _first = JournaledLog::open(dir.path(), bodies).unwrap();
    let second = JournaledLog::open(dir.path(), bodies);
    assert!(second.is_err());
}

#[test]
fn a_dropped_authority_frees_its_dir_while_other_threads_spawn_processes() {
    let dir = TempDir::new().unwrap();
    let program = std::env::current_exe().unwrap();
    let spawners: Vec<_> = (0..2)
        .map(|_| {
            let program = program.clone();
            std::thread::spawn(move || {
                for _ in 0..150 {
                    std::process::Command::new(&program)
                        .arg("--list")
                        .status()
                        .unwrap();
                }
            })
        })
        .collect();
    for _ in 0..500 {
        drop(JournaledLog::open(dir.path(), bodies).unwrap());
    }
    for s in spawners {
        s.join().unwrap();
    }
}

#[test]
fn a_last_line_cut_short_by_a_crash_is_dropped_on_restart() {
    let dir = TempDir::new().unwrap();
    {
        let log = JournaledLog::open(dir.path(), bodies).unwrap();
        log.append("alpha", "a1", json!(1)).unwrap();
        log.append("alpha", "a2", json!(2)).unwrap();
    }
    let journal = dir.path().join("alpha.jsonl");
    let mut text = std::fs::read_to_string(&journal).unwrap();
    text.push_str(r#"{"write_id":"a3","bo"#);
    std::fs::write(&journal, text).unwrap();
    let log = JournaledLog::open(dir.path(), bodies).unwrap();
    assert_eq!(log.snapshot("alpha").unwrap().cursor, 2);
    assert_eq!(log.append("alpha", "a3", json!(3)), Ok(Appended::New(3)));
}
