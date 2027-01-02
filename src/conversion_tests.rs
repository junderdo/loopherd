//! Tests of how a host leaves `[authority] url`, try by try, on a log of their own.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{Conversion, Paths, Tried, config_of, sharing_of};
use crate::addressed::OwnHerds;
use crate::authority::EmbeddedAuthority;
use crate::feed::{Reserve, Reserved};
use crate::herd_log::{Appended, Event, HerdLog, InProcessLog, LogError, Snapshot};
use crate::host_loop::mirror::Mirror;
use crate::host_loop::requests::Writer;
use crate::test_fakes::{HangsUp, RemoteAuthority, cloud_people};
use crate::{serve, share};

/// What a [`Scripted`] log does at each read of the herd named.
type AtRead = (String, Box<dyn Fn() + Send + Sync>);

/// A log that fails as told and remembers what was read from where.
struct Scripted {
    inner: InProcessLog,
    unreadable: Mutex<BTreeSet<String>>,
    /// How many more events each herd takes.
    takes: Mutex<BTreeMap<String, usize>>,
    reads: Mutex<Vec<(String, u64)>>,
    at_read: Mutex<Option<AtRead>>,
}

impl HerdLog for Scripted {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        match self.takes.lock().unwrap().get_mut(herd) {
            Some(0) => return Err(LogError::Transport("reset".into())),
            Some(left) => *left -= 1,
            None => {}
        }
        self.inner.append(herd, write_id, body)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.reads.lock().unwrap().push((herd.into(), cursor));
        if let Some((_, act)) = (self.at_read.lock().unwrap())
            .as_ref()
            .filter(|a| a.0 == herd)
        {
            act();
        }
        match self.unreadable.lock().unwrap().contains(herd) {
            true => Err(LogError::Internal("its journal is damaged".into())),
            false => self.inner.read_after(herd, cursor),
        }
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.inner.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.inner.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.inner.compact(herd, through)
    }
}

/// A machine paired as `desk` whose `config.toml` has `[authority] url`.
struct Desk {
    dir: tempfile::TempDir,
    _authority: HangsUp,
    paths: Paths,
    pairing: serve::Joined,
    log: Scripted,
}

/// A `loopherd host` on a [`Desk`], and what it printed.
struct Host<'a> {
    desk: &'a Desk,
    conversion: Conversion<'a>,
    said: Arc<Mutex<String>>,
}

fn paths_in(dir: &std::path::Path) -> Paths {
    Paths::of(&EmbeddedAuthority::new(dir, Some(dir))).unwrap()
}

/// A host's tries on `paths`, and what they print.
fn conversion<'a>(paths: &'a Paths, url: &'a str) -> (Conversion<'a>, Arc<Mutex<String>>) {
    let hosting = share::Hosting::new(config_of(paths), url.into(), BTreeSet::new());
    let said = Arc::new(Mutex::new(String::new()));
    let hears = said.clone();
    let mut conversion = Conversion::new(paths, url, Arc::new(hosting));
    conversion.say = Box::new(move |line| *hears.lock().unwrap() += &format!("{line}\n"));
    (conversion, said)
}

impl Desk {
    /// One that defines `herds` and published each already, with a member.
    fn publishing(herds: &[&str]) -> Desk {
        let dir = tempfile::tempdir().unwrap();
        let authority = HangsUp::hosting(dir.path());
        std::fs::create_dir_all(dir.path().join("herds")).unwrap();
        let desk = Desk {
            _authority: authority,
            paths: paths_in(dir.path()),
            pairing: serve::joined(dir.path()).unwrap(),
            log: Scripted {
                inner: InProcessLog::new(crate::herd_state::fold),
                unreadable: Mutex::default(),
                takes: Mutex::default(),
                reads: Mutex::default(),
                at_read: Mutex::default(),
            },
            dir,
        };
        for herd in herds {
            desk.define(herd, "/r");
            desk.logged(herd, "desk-adopt-1", defined());
            let member =
                json!({"kind": "ledger.member_set", "member": "m", "record": {"name": "m"}});
            desk.logged(herd, "desk-sync-2", member);
        }
        desk
    }

    fn logged(&self, herd: &str, write_id: &str, body: Value) {
        self.log.inner.append(herd, write_id, body).unwrap();
    }

    fn file(&self, herd: &str) -> PathBuf {
        self.dir.path().join(format!("herds/{herd}.toml"))
    }

    fn define(&self, herd: &str, repo: &str) {
        std::fs::write(self.file(herd), format!("repo = {repo:?}\n")).unwrap();
    }

    fn delete(&self, herd: &str) {
        std::fs::remove_file(self.file(herd)).unwrap();
    }

    /// Has `herd`'s log take only `events` more, or any number again.
    fn takes(&self, herd: &str, events: Option<usize>) {
        let mut takes = self.log.takes.lock().unwrap();
        takes.remove(herd);
        takes.extend(events.map(|events| (herd.to_string(), events)));
    }

    fn grants(&self) -> PathBuf {
        self.dir.path().join("authority/grants.json")
    }

    fn host(&self) -> Host<'_> {
        let (conversion, said) = conversion(&self.paths, &self.pairing.url);
        Host {
            desk: self,
            conversion,
            said,
        }
    }

    fn config(&self) -> String {
        std::fs::read_to_string(config_of(&self.paths)).unwrap()
    }

    /// What `herd`'s log holds, as text.
    fn log_of(&self, herd: &str) -> String {
        let events = self.log.inner.read_after(herd, 0).unwrap();
        format!("{:?}", events.iter().map(|e| &e.body).collect::<Vec<_>>())
    }
}

fn defined() -> Value {
    json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}})
}

impl Host<'_> {
    /// Tries once, then publishes what that leaves published, as the host does between tries.
    fn tries(&mut self) -> Tried {
        let desk = self.desk;
        let tried = (self.conversion).convert_through(&desk.pairing, &desk.log);
        if let Tried::Not(..) = &tried {
            let sharing = share::Sharing {
                hosted: Some(self.conversion.hosting.clone()),
                ..sharing_of(&desk.paths, &desk.pairing)
            };
            let authority = EmbeddedAuthority::new(desk.dir.path(), Some(desk.dir.path()));
            let device = Writer::Device("desk".into());
            Mirror::new(&authority, &desk.log, desk.dir.path(), device)
                .sharing(Some(sharing))
                .pass(None);
        }
        tried
    }

    /// Why a try that must not convert didn't.
    fn fails(&mut self) -> String {
        let before = self.desk.config();
        let Tried::Not(why, _) = self.tries() else {
            panic!("it converted: {}", self.desk.config());
        };
        assert_eq!(self.desk.config(), before);
        format!("{why:#}")
    }

    /// What `[shared]` lists after a try that must convert.
    fn shares(&mut self) -> String {
        if let Tried::Not(why, _) = self.tries() {
            panic!("it didn't convert: {why:#}");
        }
        let config = self.desk.config();
        let shared = config.split_once("[shared]\n");
        shared.map_or(String::new(), |(_, shared)| shared.trim().into())
    }

    fn published(&self) -> Vec<String> {
        self.conversion.hosting.published().into_iter().collect()
    }

    fn said(&self) -> String {
        self.said.lock().unwrap().clone()
    }
}

#[test]
fn a_new_herd_under_the_second_removed_ones_name_stays_here_while_the_first_removal_fails() {
    let desk = Desk::publishing(&["alpha", "beta"]);
    let mut host = desk.host();
    desk.delete("alpha");
    desk.delete("beta");
    desk.takes("alpha", Some(0));
    host.fails();
    desk.define("beta", "/secret-client");

    host.fails();
    desk.takes("alpha", None);
    let shared = host.shares();

    assert_eq!(shared, "");
    let log = desk.log_of("beta");
    assert!(
        log.contains("herd.removed") && !log.contains("secret-client"),
        "{log}"
    );
}

#[test]
fn a_removal_that_failed_on_this_machine_before_anything_was_sent_isnt_begun() {
    let desk = Desk::publishing(&["alpha", "beta"]);
    let mut host = desk.host();
    desk.delete("alpha");
    std::fs::write(desk.grants(), "{").unwrap();
    let why = host.fails();
    assert!(why.contains("grants.json"), "{why}");

    desk.define("alpha", "/edited");
    desk.log.unreadable.lock().unwrap().insert("beta".into());
    std::fs::remove_file(desk.grants()).unwrap();
    host.fails();

    let log = desk.log_of("alpha");
    assert!(
        !log.contains("herd.removed") && log.contains("/edited"),
        "{log}"
    );
    desk.log.unreadable.lock().unwrap().clear();
    assert_eq!(host.shares(), "alpha = true\nbeta = true");
}

#[test]
fn a_herd_made_under_a_name_whose_old_removal_lands_as_the_host_converts_is_named_private() {
    let desk = Desk::publishing(&["alpha"]);
    let mut host = desk.host();
    desk.delete("alpha");
    desk.takes("alpha", Some(0));
    host.fails();
    desk.define("alpha", "/secret-client");
    desk.takes("alpha", None);

    assert_eq!(host.shares(), "");

    let said = host.said();
    assert!(
        said.contains("`loopherd herd share alpha` shares it"),
        "{said}"
    );
    assert!(said.contains("published alpha's removal"), "{said}");
    assert!(!said.contains("gone here"), "{said}");
}

#[test]
fn a_herd_whose_log_was_compacted_past_its_publisher_is_neither_private_nor_ungranted() {
    let desk = Desk::publishing(&["alpha", "beta"]);
    let resume = json!({"kind": "request", "verb": "resume"});
    desk.logged("alpha", "phone-1", resume);
    desk.log.inner.compact("alpha", 2).unwrap();
    let grant = json!({"card": "1", "host": "tower", "at": "2026-12-01T10:00:00Z"});
    let kept = json!({"url": desk.pairing.url, "herds": {"alpha": {"pr-1": grant}}});
    std::fs::write(desk.grants(), kept.to_string()).unwrap();
    let mut host = desk.host();

    for _ in 0..2 {
        let why = host.fails();
        assert!(why.contains("can't tell who publishes alpha"), "{why}");
    }

    assert_eq!(host.published(), ["beta"]);
    let now = std::fs::read_to_string(desk.grants()).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&now).unwrap(), kept);
    // It names one again.
    desk.logged("alpha", "desk-sync-4", defined());
    assert_eq!(host.shares(), "alpha = true\nbeta = true");
}

#[test]
fn a_herd_whose_log_cant_be_read_holds_back_the_conversion_and_no_other_herd() {
    let desk = Desk::publishing(&["alpha", "beta", "gone"]);
    desk.delete("gone");
    desk.log.unreadable.lock().unwrap().insert("alpha".into());
    let mut host = desk.host();

    let why = host.fails();
    assert!(why.contains("alpha") && why.contains("damaged"), "{why}");
    assert_eq!(host.published(), ["beta"]);
    assert!(desk.log_of("gone").contains("herd.removed"));

    desk.log.unreadable.lock().unwrap().clear();
    desk.log.unreadable.lock().unwrap().insert("beta".into());
    host.fails();
    // One already published goes on.
    assert_eq!(host.published(), ["alpha", "beta"]);
    desk.log.unreadable.lock().unwrap().clear();
    assert_eq!(host.shares(), "alpha = true\nbeta = true");
}

#[test]
fn a_try_that_finds_nothing_new_in_a_log_doesnt_read_it_from_its_start_again() {
    let desk = Desk::publishing(&["alpha", "beta", "gone"]);
    desk.delete("gone");
    desk.takes("gone", Some(0));
    let mut host = desk.host();
    let tries = |host: &mut Host| {
        desk.log.reads.lock().unwrap().clear();
        // Without the pass that publishes, whose reads are its own.
        let tried = (host.conversion).convert_through(&desk.pairing, &desk.log);
        assert!(matches!(tried, Tried::Not(..)));
        desk.log.reads.lock().unwrap().clone()
    };
    assert!(tries(&mut host).contains(&("alpha".into(), 0)));

    let again = tries(&mut host);

    assert!(again.iter().any(|(herd, _)| herd == "alpha"), "{again:?}");
    assert!(again.iter().all(|(_, cursor)| *cursor > 0), "{again:?}");
}

#[test]
fn a_herd_defined_again_as_its_removal_is_about_to_be_sent_has_the_host_try_again() {
    let desk = Desk::publishing(&["alpha"]);
    let mut host = desk.host();
    desk.delete("alpha");
    let file = desk.file("alpha");
    let back = move || std::fs::write(&file, "repo = \"/r\"\n").unwrap();
    *desk.log.at_read.lock().unwrap() = Some(("alpha".into(), Box::new(back)));

    let why = host.fails();

    assert!(why.contains("alpha"), "{why}");
    assert_eq!(host.shares(), "alpha = true");
    assert!(!desk.log_of("alpha").contains("herd.removed"));
}

#[test]
fn a_herd_made_while_the_host_was_removing_others_is_named_too() {
    let desk = Desk::publishing(&["alpha"]);
    let mut host = desk.host();
    desk.delete("alpha");
    let file = desk.file("new");
    let made = move || std::fs::write(&file, "repo = \"/r\"\n").unwrap();
    // First read once every herd here was looked up.
    *desk.log.at_read.lock().unwrap() = Some(("alpha".into(), Box::new(made)));

    host.fails();

    assert_eq!(host.shares(), "");
    let said = host.said();
    assert!(
        said.contains("`loopherd herd share new` shares it"),
        "{said}"
    );
}

#[test]
fn a_removal_cut_short_is_finished_by_a_host_started_since_with_its_members() {
    for made_since in [false, true] {
        let desk = Desk::publishing(&["alpha"]);
        desk.delete("alpha");
        desk.takes("alpha", Some(1));
        desk.host().fails();
        let log = desk.log_of("alpha");
        assert!(
            log.contains("herd.removed") && !log.contains("member_removed"),
            "{log}"
        );
        if made_since {
            desk.define("alpha", "/secret-client");
        }
        desk.takes("alpha", None);

        assert_eq!(desk.host().shares(), "");

        let log = desk.log_of("alpha");
        assert!(log.contains("ledger.member_removed"), "{log}");
        assert!(!log.contains("secret-client"), "{log}");
    }
}

#[test]
fn a_host_restarted_before_any_of_a_removal_landed_still_finishes_it() {
    let desk = Desk::publishing(&["alpha"]);
    desk.delete("alpha");
    desk.takes("alpha", Some(0));
    desk.host().fails();
    desk.define("alpha", "/secret-client");

    let mut host = desk.host();
    host.fails();
    assert_eq!(host.published(), [""; 0]);
    desk.takes("alpha", None);
    assert_eq!(host.shares(), "");

    let log = desk.log_of("alpha");
    assert!(
        log.contains("herd.removed") && !log.contains("secret-client"),
        "{log}"
    );
}

#[test]
fn a_herd_another_machine_took_over_stops_the_feed_until_the_conversion_which_names_that_machine() {
    let dir = tempfile::tempdir().unwrap();
    let _remote = RemoteAuthority::hosting(dir.path(), cloud_people(), "p-dana");
    let pairing = serve::joined(dir.path()).unwrap();
    (pairing.log.append("alpha", "desk-adopt-1", defined())).unwrap();
    std::fs::create_dir_all(dir.path().join("herds")).unwrap();
    std::fs::write(dir.path().join("herds/alpha.toml"), "repo = \"/r\"\n").unwrap();
    let kept = json!({"url": pairing.url, "herds": {"alpha": {}}});
    std::fs::write(dir.path().join("authority/grants.json"), kept.to_string()).unwrap();
    // This machine is another device now, so the publisher is a stranger to it.
    let client = dir.path().join("authority/client.json");
    let text = std::fs::read_to_string(&client).unwrap();
    std::fs::write(&client, text.replace("\"desk\"", "\"laptop\"")).unwrap();
    let reserve = || {
        let own = OwnHerds::new(dir.path().into(), dir.path().into(), "laptop".into());
        own.reserve("alpha", "pr-1", "1")
            .map(|(reserved, _)| reserved)
    };
    let stopped = reserve().unwrap_err().to_string();
    assert!(stopped.starts_with("desk publishes alpha now"), "{stopped}");

    let paths = paths_in(dir.path());
    let (mut conversion, said) = conversion(&paths, &pairing.url);
    assert!(matches!(conversion.attempt(), Tried::Converted));

    let said = said.lock().unwrap();
    assert!(said.contains("desk publishes a herd alpha there"), "{said}");
    assert!(said.contains("is private"), "{said}");
    assert_eq!(reserve().unwrap(), Reserved::Granted);
}

#[test]
fn a_herd_another_machine_may_have_taken_over_before_a_compaction_is_neither_removed_nor_shared() {
    for gone in [true, false] {
        let desk = Desk::publishing(&["alpha", "beta"]);
        desk.log.unreadable.lock().unwrap().insert("beta".into());
        let mut host = desk.host();
        host.fails();
        assert_eq!(host.published(), ["alpha"]);

        // Never read here.
        desk.logged("alpha", "laptop-sync-90", defined());
        let head = desk.log.inner.snapshot("alpha").unwrap().cursor;
        desk.log.inner.compact("alpha", head).unwrap();
        desk.log.unreadable.lock().unwrap().clear();
        if gone {
            desk.delete("alpha");
            assert_eq!(host.shares(), "beta = true");
            assert!(host.said().contains("alpha is left on"), "{}", host.said());
        } else {
            for _ in 0..2 {
                let why = host.fails();
                assert!(why.contains("can't tell who publishes alpha"), "{why}");
                assert_eq!(host.published(), ["beta"]);
            }
        }

        let state = desk.log.inner.snapshot("alpha").unwrap();
        assert_eq!((state.state["herd"].is_null(), state.cursor), (false, head));
    }
}

#[test]
fn a_herd_taken_over_and_compacted_as_its_removal_is_about_to_be_sent_isnt_removed() {
    let desk = Desk::publishing(&["alpha"]);
    let mut host = desk.host();
    desk.delete("alpha");
    let device = Writer::Device("desk".into());
    let authority = EmbeddedAuthority::new(desk.dir.path(), Some(desk.dir.path()));
    let known = host.conversion.publishers.clone();
    assert!(!known.others(&device, &desk.log, "alpha").unwrap());
    desk.logged("alpha", "laptop-sync-90", defined());
    let head = desk.log.inner.snapshot("alpha").unwrap().cursor;
    desk.log.inner.compact("alpha", head).unwrap();

    let removed = Mirror::new(&authority, &desk.log, desk.dir.path(), device)
        .knowing(known)
        .publish_removed("alpha", 1);

    let why = format!("{:#}", removed.unwrap_err());
    assert!(why.contains("can't tell who publishes alpha"), "{why}");
    assert_eq!(desk.log.inner.snapshot("alpha").unwrap().cursor, head);
    assert_eq!(host.shares(), "");
}

#[test]
fn a_removal_that_couldnt_be_kept_as_begun_costs_no_grants() {
    let desk = Desk::publishing(&["alpha"]);
    let grant = json!({"card": "1", "host": "desk", "at": "2026-12-01T10:00:00Z"});
    let kept = json!({"url": desk.pairing.url, "herds": {"alpha": {"pr-1": grant}}});
    std::fs::write(desk.grants(), kept.to_string()).unwrap();
    let file = desk.dir.path().join("authority/removing.json");
    desk.delete("alpha");
    // Made unwritable once it was read.
    let blocked = file.clone();
    let block = move || std::fs::create_dir_all(&blocked).unwrap();
    *desk.log.at_read.lock().unwrap() = Some(("alpha".into(), Box::new(block)));
    let mut host = desk.host();

    let why = host.fails();

    assert!(why.contains("removing.json"), "{why}");
    let now = std::fs::read_to_string(desk.grants()).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&now).unwrap(), kept);
}

#[test]
fn an_unreadable_record_of_begun_removals_says_what_to_do() {
    let desk = Desk::publishing(&["alpha"]);
    std::fs::write(desk.dir.path().join("authority/removing.json"), "").unwrap();

    let why = desk.host().fails();

    assert!(why.contains("removing.json"), "{why}");
    assert!(
        why.contains("delete it") && why.contains("docs/authority.md"),
        "{why}"
    );
}

#[test]
fn every_herd_that_holds_back_the_conversion_is_named() {
    let desk = Desk::publishing(&["alpha", "beta"]);
    let herds = ["alpha".to_string(), "beta".to_string()];
    desk.log.unreadable.lock().unwrap().extend(herds);

    let why = desk.host().fails();

    assert!(why.contains("alpha") && why.contains("beta"), "{why}");
}

#[test]
fn a_herd_whose_publisher_cant_be_told_doesnt_stop_a_private_ones_feed() {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
    let _remote = RemoteAuthority::hosting_log(dir.path(), cloud_people(), "p-dana", log.clone());
    log.append("alpha", "desk-adopt-1", defined()).unwrap();
    let resume = json!({"kind": "request", "verb": "resume"});
    log.append("alpha", "phone-1", resume).unwrap();
    log.compact("alpha", 1).unwrap();
    let own = OwnHerds::new(dir.path().into(), dir.path().into(), "desk".into());
    // Without a host neither is asked about, as no name could be granted.
    let _lock = crate::host_loop::take_host_lock(dir.path()).unwrap();
    let pairing = serve::joined(dir.path()).unwrap();
    let sharing = sharing_of(&paths_in(dir.path()), &pairing);
    let _told = share::HostFile::write(&sharing).unwrap();

    let stopped = own.reserve("alpha", "pr-1", "1").unwrap_err().to_string();
    assert!(stopped.contains("no full record"), "{stopped}");

    let (reserved, _) = own.reserve("gamma", "pr-2", "2").unwrap();
    assert_eq!(reserved, Reserved::Granted);
}

#[test]
fn a_removal_whose_grants_cant_be_written_isnt_begun() {
    let desk = Desk::publishing(&["alpha", "beta"]);
    let grant = json!({"card": "1", "host": "desk", "at": "2026-12-01T10:00:00Z"});
    let kept = json!({"url": desk.pairing.url, "herds": {"alpha": {"pr-1": grant}}});
    std::fs::write(desk.grants(), kept.to_string()).unwrap();
    let lock = desk.grants().with_extension("lock");
    std::fs::create_dir(&lock).unwrap();
    let mut host = desk.host();
    desk.delete("alpha");

    let why = host.fails();

    assert!(why.contains("grants.lock"), "{why}");
    assert!(!desk.dir.path().join("authority/removing.json").exists());
    let now = std::fs::read_to_string(desk.grants()).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&now).unwrap(), kept);
    std::fs::remove_dir(&lock).unwrap();
    desk.define("alpha", "/r");
    assert_eq!(host.shares(), "alpha = true\nbeta = true");
    assert!(!desk.log_of("alpha").contains("herd.removed"));
}

#[test]
fn a_removal_another_machine_may_have_begun_before_a_compaction_isnt_finished_here() {
    let desk = Desk::publishing(&["alpha", "beta"]);
    desk.log.unreadable.lock().unwrap().insert("beta".into());
    let mut host = desk.host();
    host.fails();
    // Never read here; its member's record is still to be removed.
    let member = json!({"kind": "ledger.member_set", "member": "n", "record": {"name": "n"}});
    desk.logged("alpha", "laptop-sync-89", member);
    desk.logged("alpha", "laptop-sync-90", json!({"kind": "herd.removed"}));
    let head = desk.log.inner.snapshot("alpha").unwrap().cursor;
    desk.log.inner.compact("alpha", head).unwrap();
    desk.log.unreadable.lock().unwrap().clear();
    desk.delete("alpha");

    assert_eq!(host.shares(), "beta = true");

    assert_eq!(desk.log.inner.snapshot("alpha").unwrap().cursor, head);
}
