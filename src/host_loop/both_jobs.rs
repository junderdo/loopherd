//! One `loopherd host` on a machine that shares a herd and runs a member of a followed one (D508 item 12).

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::bail;
use serde_json::{Value, json};

use super::mirror::Mirror;
use super::requests::{People, Requests, Writer};
use super::{HostLoop, Job, MembersHost, run_jobs};
use crate::authority::{Authority, EmbeddedAuthority};
use crate::herd::Paths;
use crate::herd_log::{
    Appended, Batches, Event, Follow, Followed, HerdLog, InProcessLog, LogError, Snapshot, Write,
};
use crate::herdr::events::Subscription;
use crate::herdr::fake::{FakeHerdr, FakeSubscriber};
use crate::joined::{Dirs, Follows, Members};
use crate::report::{Body, Entry, Kind};
use crate::share::Sharing;
use crate::subagent_view::screens::MAIN_VIEW;
use crate::tui::watcher::SharedWatch;

const URL: &str = "https://cloud.example:443";
const KEY: [u8; 32] = [3; 32];
const POLL: Duration = Duration::from_millis(10);

/// The laptop's members: each one's herd and pane.
const MEMBERS: [(&str, &str, &str); 3] = [
    ("my-1", "mine", "w9:p1"),
    ("z-1", "zeta", "w9:p2"),
    ("pr-7", "alpha", "w9:p3"),
];

/// A laptop with herd `mine`, private, and `zeta`, shared, that follows
/// `alpha`, which `desk` publishes, and runs a member of each.
struct Laptop {
    root: tempfile::TempDir,
    log: Arc<InProcessLog>,
    herdr: FakeHerdr,
    subscriber: FakeSubscriber,
    follows: Arc<Mutex<Opened>>,
    hasty: Hasty,
}

/// Which writes sent in batches the log refuses as too fast, by how many of
/// them came before, taking those behind them.
#[derive(Default)]
struct Hasty {
    refuses: Mutex<BTreeSet<usize>>,
    batched: AtomicUsize,
}

/// A [`Laptop`]'s log, as `loopherd host` sends to it.
struct Sent<'a>(&'a InProcessLog, &'a Hasty);

struct Batched<'a>(&'a Sent<'a>, &'a str);

impl Batches for Batched<'_> {
    fn append(&mut self, writes: &[Write]) -> Vec<Result<Appended, LogError>> {
        let Batched(Sent(log, hasty), herd) = self;
        let take = |write: &Write| {
            let before = hasty.batched.fetch_add(1, Ordering::SeqCst);
            match hasty.refuses.lock().unwrap().remove(&before) {
                true => Err(crate::test_fakes::too_fast()),
                false => log.append(herd, &write.id, write.body.clone()),
            }
        };
        writes.iter().map(take).collect()
    }
}

impl HerdLog for Sent<'_> {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        self.0.append(herd, write_id, body)
    }

    fn batches<'a>(&'a self, herd: &'a str) -> Box<dyn Batches + 'a> {
        Box::new(Batched(self, herd))
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.0.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.0.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.0.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.0.compact(herd, through)
    }
}

/// The follows both jobs opened, each as its job and herd.
#[derive(Default)]
struct Opened {
    ever: Vec<String>,
    now: BTreeSet<String>,
}

/// A follow that hears nothing, open until dropped.
struct Counted(String, Arc<Mutex<Opened>>);

impl Follow for Counted {
    fn next(&mut self) -> Result<Followed, LogError> {
        std::thread::sleep(POLL);
        Ok(Followed::CaughtUp(0))
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.1.lock().unwrap().now.remove(&self.0);
    }
}

impl Laptop {
    fn new() -> Laptop {
        let root = tempfile::tempdir().unwrap();
        let config = format!("authority = \"{URL}\"\nhost = \"laptop\"\n[shared]\nzeta = true\n");
        std::fs::write(root.path().join("config.toml"), config).unwrap();
        let mut stores = EmbeddedAuthority::at(root.path());
        for herd in ["mine", "zeta"] {
            let herds = stores.herds();
            herds
                .create(herd, "repo = \"/r\"\n", &[], &|| Ok(()))
                .unwrap();
        }
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        log.append("alpha", "desk-adopt-1", defined).unwrap();
        let mut herdr = FakeHerdr::new(&[("w9", "desk")]);
        for (name, herd, pane) in MEMBERS {
            let record = record(name, herd, pane, "laptop");
            stores.ledger_mut().record(record).unwrap();
            herdr = herdr.with_live_agent(Some(name), None, pane);
            herdr.set_screen(pane, MAIN_VIEW);
        }
        let elsewhere = record("z-2", "zeta", "w1:p1", "tower");
        stores.ledger_mut().record(elsewhere).unwrap();
        Laptop {
            root,
            log,
            herdr,
            subscriber: FakeSubscriber::default(),
            follows: Arc::default(),
            hasty: Hasty::default(),
        }
    }

    /// Puts a folder where `member`'s mailbox is.
    fn make_unreadable(&self, member: &str) {
        let stores = EmbeddedAuthority::at(self.root.path());
        let body = Body::report(Kind::Done, "to be unreadable");
        let entry = Entry::new(SystemTime::now(), body);
        stores.mailboxes().append(member, &entry).unwrap();
        let mut dirs = vec![self.root.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if std::fs::read_to_string(&path)
                    .is_ok_and(|text| text.contains("to be unreadable"))
                {
                    std::fs::remove_file(&path).unwrap();
                    return std::fs::create_dir(path).unwrap();
                }
            }
        }
        panic!("{member} has no mailbox file");
    }

    fn follows_of(&self, job: &'static str) -> Arc<Follows> {
        let follows = self.follows.clone();
        Arc::new(move |herd: &str, _: u64| {
            let name = format!("{job} {herd}");
            let mut opened = follows.lock().unwrap();
            opened.ever.push(name.clone());
            opened.now.insert(name.clone());
            Box::new(Counted(name, follows.clone())) as Box<dyn Follow>
        })
    }

    fn places(&self) -> std::path::PathBuf {
        self.root.path().join("authority/host/here")
    }

    fn sharing(&self) -> Sharing {
        Sharing {
            config_dir: self.root.path().into(),
            state: self.root.path().into(),
            url: URL.into(),
            key: KEY,
            device: "laptop".into(),
            hosted: None,
            serving: None,
        }
    }

    /// Runs both jobs as `loopherd host` does until `holds`, and some passes more.
    fn host_until(&self, what: &str, holds: impl Fn() -> bool) {
        let dir = self.root.path();
        let dirs = Dirs {
            state: dir,
            config: dir,
            home: dir,
        };
        let paths = Paths::under(dir);
        let places = self.places();
        let watch = SharedWatch::new(self.subscriber.clone());
        let sent = Sent(&self.log, &self.hasty);
        let publish = |stop: &Arc<AtomicBool>| {
            let host = HostLoop {
                log: &sent,
                hosting: Some(self.follows_of("publishing")),
                label: Writer::Device("laptop".into()),
                desk: crate::test_fakes::desk(
                    EmbeddedAuthority::at(dir),
                    &paths,
                    &self.herdr,
                    People::Remote,
                ),
                watch: watch.view(),
                places: Some(places.clone()),
                request_poll: POLL,
                sharing: Some(self.sharing()),
            };
            host.run(stop.clone());
            Ok(())
        };
        let passes = AtomicUsize::new(0);
        let host_members = |stop: &Arc<AtomicBool>| {
            let host = MembersHost {
                log: self.log.clone(),
                hosting: self.follows_of("members"),
                key: KEY,
                url: URL,
                dirs,
                desk: crate::test_fakes::desk(
                    crate::joined::hosting(dirs, &KEY, URL, Members::Own)?,
                    &paths,
                    &self.herdr,
                    People::Remote,
                ),
                places: Some(places.clone()),
                watch: watch.view(),
                poll: POLL,
            };
            host.run(stop);
            Ok(())
        };
        let counting = |_: &Arc<AtomicBool>| {
            passes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let jobs = [
            Job {
                does: "publishing",
                run: &publish,
            },
            Job {
                does: "hosting members",
                run: &host_members,
            },
            Job {
                does: "counting",
                run: &counting,
            },
        ];
        let stop = Arc::new(AtomicBool::new(false));
        let held = std::thread::scope(|scope| {
            let running = scope.spawn(|| run_jobs(&jobs, POLL, POLL, &stop));
            let given_up = Instant::now() + Duration::from_secs(30);
            let wait = |holds: &dyn Fn() -> bool| {
                while !holds() && Instant::now() < given_up {
                    std::thread::sleep(POLL);
                }
                holds()
            };
            let held = wait(&holds);
            // So anything run or sent twice shows.
            let seen = passes.load(Ordering::SeqCst);
            wait(&|| passes.load(Ordering::SeqCst) > seen + 20);
            stop.store(true, Ordering::SeqCst);
            running.join().unwrap();
            held
        });
        assert!(held, "timed out: {what}: {:#?}", self.logs());
    }

    fn bodies(&self, herd: &str) -> Vec<Value> {
        let events = self.log.read_after(herd, 0).unwrap_or_default();
        events.into_iter().map(|event| event.body).collect()
    }

    fn logs(&self) -> Vec<(String, Vec<Value>)> {
        let herds = self.log.herds().unwrap().into_iter();
        herds
            .map(|herd| (herd.clone(), self.bodies(&herd)))
            .collect()
    }

    /// How many of `herd`'s events are of `kind`, or requests of that verb, for `member`.
    fn count(&self, herd: &str, kind: &str, member: &str) -> usize {
        let of = |body: &&Value| {
            (body["kind"] == kind || body["verb"] == kind && body["kind"] == "request")
                && body["member"] == member
        };
        self.bodies(herd).iter().filter(of).count()
    }

    fn ask(&self, herd: &str, member: &str, text: &str, host: Option<&str>) -> u64 {
        let mut body = json!({"kind": "request", "verb": "tell", "member": member, "text": text});
        if let Some(host) = host {
            body["host"] = json!(host);
        }
        let id = format!("phone-{text}");
        match self.log.append(herd, &id, body).unwrap() {
            crate::herd_log::Appended::New(seq) => seq,
            appended => panic!("{appended:?}"),
        }
    }

    /// The codes request `seq` in `herd`'s log was answered with.
    fn answers(&self, herd: &str, seq: u64) -> Vec<i64> {
        let done = |body: &Value| body["kind"] == "request.done" && body["request"] == seq;
        let bodies = self.bodies(herd).into_iter().filter(done);
        bodies.map(|body| body["code"].as_i64().unwrap()).collect()
    }
}

fn record(name: &str, herd: &str, pane: &str, host: &str) -> crate::ledger::AgentRecord {
    serde_json::from_value(json!({
        "name": name, "pane_id": pane, "session_id": null, "repo": "/r",
        "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
        "created": "2026-12-19T00:00:00Z", "herd": herd, "host": host,
    }))
    .unwrap()
}

#[test]
fn one_host_sends_each_kind_of_members_writes_where_they_go_and_runs_each_request_once() {
    let laptop = Laptop::new();
    laptop.host_until("the shared herd published and the member sent", || {
        laptop.count("zeta", "ledger.member_set", "z-1") == 1
            && laptop.count("zeta", "pane.state", "z-1") > 0
            && laptop.count("alpha", "pane_state", "pr-7") > 0
    });
    let ours = [
        ("zeta", laptop.ask("zeta", "z-1", "one", None)),
        ("zeta", laptop.ask("zeta", "z-1", "two", Some("laptop"))),
        (
            "alpha",
            laptop.ask("alpha", "pr-7", "three", Some("laptop")),
        ),
    ];
    let others = [
        ("zeta", laptop.ask("zeta", "z-2", "four", Some("tower"))),
        ("alpha", laptop.ask("alpha", "pr-7", "five", None)),
        ("alpha", laptop.ask("alpha", "a-1", "six", Some("tower"))),
    ];

    // A second host, which starts from the places the first kept.
    laptop.host_until("each request here answered", || {
        ours.iter()
            .all(|(herd, seq)| !laptop.answers(herd, *seq).is_empty())
    });
    laptop.host_until("nothing more", || true);

    for (herd, seq) in ours {
        assert_eq!(laptop.answers(herd, seq), [0], "{herd} {seq}");
    }
    for (herd, seq) in others {
        assert!(laptop.answers(herd, seq).is_empty(), "{herd} {seq}");
    }
    let mut prompts = laptop.herdr.prompts();
    prompts.sort();
    let told = [("pr-7", "three"), ("z-1", "one"), ("z-1", "two")];
    assert_eq!(prompts, told.map(|(m, t)| (m.to_string(), t.to_string())));

    assert_eq!(laptop.log.herds().unwrap(), ["alpha", "zeta"]);
    assert_eq!(laptop.count("alpha", "member_set", "pr-7"), 1);
    assert_eq!(laptop.count("zeta", "ledger.member_set", "z-1"), 1);
    let has = |herd: &str, words: &[&str]| {
        let text = json!(laptop.bodies(herd)).to_string();
        words.iter().any(|word| text.contains(word))
    };
    assert!(!has("alpha", &["my-1", "mine", "z-1", "zeta"]));
    assert!(!has("zeta", &["my-1", "mine", "pr-7", "alpha"]));
}

#[test]
fn the_place_kept_for_a_followed_herd_outlives_the_publisher_beside_a_herd_file_of_its_name() {
    let laptop = Laptop::new();
    laptop.host_until("the followed herd's member sent", || {
        laptop.count("alpha", "member_set", "pr-7") == 1
    });
    let dir = laptop.root.path();
    let herds = EmbeddedAuthority::at(dir);
    let herds = herds.herds();
    herds
        .create("alpha", "repo = \"/r\"\n", &[], &|| Ok(()))
        .unwrap();
    let asked = laptop.ask("alpha", "pr-7", "hi", Some("laptop"));
    laptop.host_until("the request answered", || {
        !laptop.answers("alpha", asked).is_empty()
    });
    let kept = || std::fs::read_to_string(laptop.places().join("alpha.json")).ok();
    let before = kept();
    assert!(before.is_some());

    // Alone, as the members' runner would write a lost place again.
    let mut publisher = Requests::new(Writer::Device("laptop".into()), Some(laptop.places()))
        .sharing(Some(laptop.sharing()));
    let paths = Paths::under(dir);
    let desk = crate::test_fakes::desk(
        EmbeddedAuthority::at(dir),
        &paths,
        &laptop.herdr,
        People::Remote,
    );
    assert_eq!(publisher.pass(&*laptop.log, &desk), Vec::<String>::new());

    assert_eq!(kept(), before);
    laptop.host_until("nothing more", || true);
    assert_eq!(laptop.answers("alpha", asked), [0]);
    let told = [("pr-7".to_string(), "hi".to_string())];
    assert_eq!(laptop.herdr.prompts(), told);
}

#[test]
fn both_jobs_share_one_herdr_subscription() {
    let laptop = Laptop::new();
    let status = |pane: &str| Subscription::AgentStatusChanged(pane.to_string());

    laptop.host_until("one status connection for both jobs' panes", || {
        let open = laptop.subscriber.open();
        open.len() == 2 && open[1] == [status("w9:p2"), status("w9:p3")]
    });
}

#[test]
fn a_herd_of_one_job_that_cant_be_read_leaves_the_other_job_going() {
    for (unreadable, herd, kind, member) in [
        ("z-1", "alpha", "member_set", "pr-7"),
        ("pr-7", "zeta", "ledger.member_set", "z-1"),
    ] {
        let laptop = Laptop::new();
        laptop.make_unreadable(unreadable);

        laptop.host_until(&format!("{member} sent beside {unreadable}"), || {
            laptop.count(herd, kind, member) == 1
        });
    }
}

#[test]
fn a_shared_herds_new_member_cant_take_a_name_a_followed_herds_member_had_here() {
    let laptop = Laptop::new();
    laptop.host_until("published", || !laptop.bodies("zeta").is_empty());
    let record = json!(record("pr-7", "zeta", "w1:p1", "tower"));
    let ask = json!({
        "kind": "request", "verb": "member_set", "member": "pr-7", "record": record,
        "actor": {"person": "p-olive", "device": "tower", "role": "owner"},
    });
    laptop.log.append("zeta", "tower-1", ask).unwrap();

    let refused = || {
        let done = |body: &Value| body["kind"] == "request.done" && body["code"] == 2;
        laptop.bodies("zeta").iter().any(done)
    };
    laptop.host_until("the name refused", refused);

    let entries = EmbeddedAuthority::at(laptop.root.path());
    let entries = entries.ledger().entries().unwrap();
    assert_eq!(entries["pr-7"].herd.as_deref(), Some("alpha"));
}

#[test]
fn a_job_that_fails_or_panics_is_begun_again_while_the_other_goes_on() {
    let (failing, panicking) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let fails = |_: &Arc<AtomicBool>| {
        failing.fetch_add(1, Ordering::SeqCst);
        bail!("no authority")
    };
    let panics = |_: &Arc<AtomicBool>| {
        panicking.fetch_add(1, Ordering::SeqCst);
        panic!("a bug")
    };
    // Ends only once both others were begun again beside it.
    let goes_on = |stop: &Arc<AtomicBool>| {
        let given_up = Instant::now() + Duration::from_secs(20);
        let begun = || {
            failing
                .load(Ordering::SeqCst)
                .min(panicking.load(Ordering::SeqCst))
        };
        while begun() < 3 && Instant::now() < given_up {
            std::thread::sleep(POLL);
        }
        stop.store(true, Ordering::SeqCst);
        Ok(())
    };
    let jobs = [
        Job {
            does: "failing",
            run: &fails,
        },
        Job {
            does: "panicking",
            run: &panics,
        },
        Job {
            does: "going on",
            run: &goes_on,
        },
    ];

    run_jobs(&jobs, POLL, POLL, &stop);

    assert!(failing.load(Ordering::SeqCst) >= 3);
    assert!(panicking.load(Ordering::SeqCst) >= 3);
}

#[test]
fn a_machine_that_shares_and_follows_no_herd_reads_none_of_the_others_herds() {
    let laptop = Laptop::new();
    let config = laptop.root.path().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("follow = []\n{text}")).unwrap();
    let asked = laptop.ask("alpha", "pr-7", "hi", Some("laptop"));

    laptop.host_until("published", || !laptop.bodies("zeta").is_empty());

    assert_eq!(laptop.answers("alpha", asked), Vec::<i64>::new());
    assert_eq!(laptop.count("alpha", "member_set", "pr-7"), 0);
    assert!(laptop.herdr.prompts().is_empty());
}

#[test]
fn an_unfollow_makes_the_members_job_let_go_of_the_herd_and_leaves_the_publishing_job_alone() {
    // With a followed herd left, and with none.
    for left in [&["beta"][..], &[]] {
        let laptop = Laptop::new();
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        laptop.log.append("beta", "desk-adopt-2", defined).unwrap();
        let open = |followed: &[&str]| {
            let members = followed.iter().map(|herd| format!("members {herd}"));
            let wanted = members.chain(["publishing zeta".to_string()]).collect();
            laptop.follows.lock().unwrap().now == wanted
        };
        // A runner that kept no place yet skips what was asked before it came.
        let ready = || laptop.places().join("zeta.json").exists() && open(&["alpha", "beta"]);
        let (unfollowed, asked) = (Cell::new(false), Cell::new(None));

        laptop.host_until(&format!("alpha let go of beside {left:?}"), || {
            if let Some(seq) = asked.get() {
                return !laptop.answers("zeta", seq).is_empty();
            }
            if !unfollowed.get() && ready() {
                let config = laptop.root.path().join("config.toml");
                let left = left.iter().map(|herd| herd.to_string()).collect();
                crate::config::set_follow(&config, &left).unwrap();
                unfollowed.set(true);
            }
            if unfollowed.get() && open(left) {
                laptop.ask("alpha", "pr-7", "late", Some("laptop"));
                asked.set(Some(laptop.ask("zeta", "z-1", "still", None)));
            }
            false
        });

        assert_eq!(laptop.answers("zeta", asked.get().unwrap()), [0]);
        let told = [("z-1".to_string(), "still".to_string())];
        assert_eq!(laptop.herdr.prompts(), told);
        let ever = laptop.follows.lock().unwrap().ever.clone();
        let publishing = ever.iter().filter(|name| *name == "publishing zeta");
        assert_eq!(publishing.count(), 1, "{ever:?}");
    }
}

#[test]
fn a_herd_taken_off_the_list_is_let_go_of_while_another_goes_on_being_published() {
    let laptop = Laptop::new();
    let config = laptop.root.path().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{text}mine = true\n")).unwrap();
    let open = |herd: &str| {
        let job = format!("publishing {herd}");
        laptop.follows.lock().unwrap().now.contains(&job)
    };
    let delisted = Cell::new(false);

    laptop.host_until("mine let go of", || {
        if !delisted.get() && open("mine") && open("zeta") {
            crate::config::remove_share(&config, "mine").unwrap();
            delisted.set(true);
        }
        delisted.get() && !open("mine")
    });

    assert!(
        laptop
            .follows
            .lock()
            .unwrap()
            .ever
            .contains(&"publishing zeta".into())
    );
}

#[test]
fn a_herd_a_command_is_sending_is_hosted_meanwhile_and_the_others_are_published_and_answered() {
    let laptop = Laptop::new();
    let config = laptop.root.path().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{text}mine = true\n")).unwrap();
    // As `herd share` has it once the first event landed.
    let sending = laptop.sharing().sending("mine").unwrap();
    let defined = json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
    laptop
        .log
        .append("mine", "laptop-adopt-1", defined)
        .unwrap();
    laptop.host_until("both hosted, and the other published", || {
        let follows = laptop.follows.lock().unwrap();
        // A runner that kept no place yet skips what was asked before it came.
        let hosted = |herd: &str| {
            follows.now.contains(&format!("publishing {herd}"))
                && laptop.places().join(format!("{herd}.json")).exists()
        };
        hosted("mine") && hosted("zeta") && laptop.count("zeta", "ledger.member_set", "z-1") == 1
    });

    let asked = [
        ("zeta", laptop.ask("zeta", "z-1", "one", None)),
        ("mine", laptop.ask("mine", "my-1", "two", None)),
    ];
    laptop.host_until("requests to both answered", || {
        let answered = |(herd, seq): &(&str, u64)| !laptop.answers(herd, *seq).is_empty();
        asked.iter().all(answered)
    });
    for (herd, seq) in asked {
        assert_eq!(laptop.answers(herd, seq), [0], "{herd}");
    }
    let sent = laptop.count("mine", "ledger.member_set", "my-1");
    assert_eq!(sent, 0, "the host sent what the command is to send");

    drop(sending);
    laptop.host_until("the rest sent once the command is done", || {
        laptop.count("mine", "ledger.member_set", "my-1") == 1
    });
}

/// Once an event refused partway through a batch has others land twice, the
/// requests around them still run once each, and a member's entries that its
/// own machine sends again, as the log seemed to lack them, are added once.
#[test]
fn nothing_is_acted_on_twice_for_what_lands_twice_behind_a_refused_event_of_the_hosts() {
    assert_acted_on_once(false);
}

#[test]
fn nothing_is_acted_on_twice_for_what_lands_twice_behind_a_refused_event_of_a_share() {
    assert_acted_on_once(true);
}

/// With `zeta` sent by a command, or else by the host itself.
fn assert_acted_on_once(by_command: bool) {
    for shared in ["true", "\"2026-12-01T00:00:00Z\""] {
        let laptop = Laptop::new();
        let config = laptop.root.path().join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, text.replace("true", shared)).unwrap();
        let entry = |n: usize| {
            let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + n as u64);
            let body = match n % 3 {
                0 => Body::report(Kind::Question, &format!("which {n}?")),
                1 => Body::Answered {},
                _ => Body::report(Kind::Done, &format!("did {n}")),
            };
            Entry::new(at, body)
        };
        let stores = EmbeddedAuthority::at(laptop.root.path());
        for n in 0..9 {
            stores.mailboxes().append("z-1", &entry(n)).unwrap();
        }
        // The tower's member's, as the tower sends them.
        let from_tower = |index: usize, id: &str| {
            let body = json!({
                "kind": "request", "verb": "mailbox_append", "member": "z-2", "index": index,
                "entry": entry(index), "host": "laptop", "actor": {"device": "tower"},
            });
            laptop.log.append("zeta", id, body).unwrap()
        };
        let host_as_it_goes_up = |what: &str, holds: &dyn Fn() -> bool| {
            let (root, sharing) = (laptop.root.path(), laptop.sharing());
            let sent = Sent(&laptop.log, &laptop.hasty);
            // Taken before the host looks, so that it leaves the herd to the command.
            let sending = by_command.then(|| sharing.sending("zeta").unwrap());
            std::thread::scope(|scope| {
                let command = sending.map(|sending| {
                    scope.spawn(move || {
                        let share = sharing.now().unwrap()["zeta"];
                        let stores = EmbeddedAuthority::at(root);
                        let device = Writer::Device("laptop".into());
                        let mirror = Mirror::new(&stores, &sent, root, device);
                        let mirror = mirror.sharing(Some(sharing));
                        mirror.publish("zeta", share, None, 6).unwrap();
                        drop(sending);
                    })
                });
                laptop.host_until(what, holds);
                if let Some(command) = command {
                    command.join().unwrap();
                }
            });
        };
        // The herd, z-1's record, and its entries: the fourth is refused.
        laptop.hasty.refuses.lock().unwrap().insert(5);
        host_as_it_goes_up("published, and its place kept", &|| {
            laptop.count("zeta", "mailbox.appended", "z-1") >= 9
                && laptop.places().join("zeta.json").exists()
        });
        let asked = laptop.ask("zeta", "z-1", "one", None);
        let sent: Vec<Appended> = (0..9)
            .map(|n| from_tower(n, &format!("tower-a-{n}")))
            .collect();
        let answered = |sent: &[Appended]| {
            sent.iter().all(|sent| match sent {
                Appended::New(seq) | Appended::Duplicate(seq) => {
                    laptop.answers("zeta", *seq) == [0]
                }
            })
        };
        laptop.host_until("its entries taken", || {
            answered(&sent) && !laptop.answers("zeta", asked).is_empty()
        });
        // And one of the tower's, as what it sent goes up.
        for n in 9..18 {
            stores.mailboxes().append("z-1", &entry(n)).unwrap();
        }
        let batched = laptop.hasty.batched.load(Ordering::SeqCst);
        laptop.hasty.refuses.lock().unwrap().insert(batched + 3);
        let asked_again = laptop.ask("zeta", "z-1", "two", None);
        let again: Vec<Appended> = (3..9)
            .map(|n| from_tower(n, &format!("tower-b-{n}")))
            .collect();
        let held = |member: &str| {
            let state = laptop.log.snapshot("zeta").unwrap().state;
            state["mailboxes"][member].as_array().map_or(0, Vec::len)
        };
        host_as_it_goes_up("all of it up", &|| {
            answered(&again)
                && !laptop.answers("zeta", asked_again).is_empty()
                && held("z-1") == 18
                && held("z-2") == 9
        });

        assert!(laptop.hasty.refuses.lock().unwrap().is_empty());
        let twice = laptop.count("zeta", "mailbox.appended", "z-1") - 18;
        assert!(twice > 0, "{shared}: nothing landed twice");
        for seq in [asked, asked_again] {
            assert_eq!(laptop.answers("zeta", seq), [0], "{shared}");
        }
        let told = ["one", "two"].map(|text| ("z-1".to_string(), text.to_string()));
        assert_eq!(laptop.herdr.prompts(), told, "{shared}");
        for (member, count) in [("z-1", 18), ("z-2", 9)] {
            let (entries, _) = stores.mailboxes().history(member).unwrap();
            let whole: Vec<Entry> = (0..count).map(entry).collect();
            assert_eq!(entries, whole, "{shared}: {member}'s own mailbox");
            let state = laptop.log.snapshot("zeta").unwrap().state;
            let whole = serde_json::to_value(whole).unwrap();
            assert_eq!(state["mailboxes"][member], whole, "{shared}: {member}'s");
        }
    }
}
