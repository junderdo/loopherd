//! What a machine that shares some of its herds answers to a request in one's log (D508).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde_json::{Value, json};

use super::requests::{self, Desk, People, Requests, Writer};
use crate::authority::{Authority, EmbeddedAuthority};
use crate::herd::Paths;
use crate::herd_log::{HerdLog, InProcessLog};
use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
use crate::ledger::Process;
use crate::lfs_lock::fake::{FakeLfs, commit_files};
use crate::lfs_lock::{LockServer, Taker, Taking};
use crate::process::FakeProcs;
use crate::share::Sharing;
use crate::worktree::testing::git;

/// What the laptop's private herd and its live member are called.
#[derive(Debug, Clone, Copy)]
struct Private<'a> {
    herd: &'a str,
    member: &'a str,
}

const TOPSECRET: Private = Private {
    herd: "topsecret",
    member: "my-1",
};

/// Names that are also words of loopherd's own answers.
const ORDINARY: [&str; 10] = [
    "machine", "host", "name", "main", "loopherd", "pane", "lock", "worktree", "source", "held",
];

/// The tasks of alpha's queue: `7`'s name a retired private member has,
/// `21`'s worktree the live one works in, `24`'s delta's dl-4 does, `31` to
/// `33` want a lock held by the private member, by dl-4 and by another git
/// user, `34`'s card is malformed and `35`'s names no lockable path, `37` has
/// a param too many and the last line's param can't be in a name.
fn tasks(private: Private) -> String {
    let Private { herd, member } = private;
    format!("7\n21\n24\n31\n32\n33\n34\n35\n36\n37 {herd} {member}\n{member}/38\n")
}

/// A laptop that shares alpha and delta and keeps the herd of a [`Private`] to itself.
struct Laptop {
    root: tempfile::TempDir,
    /// Whose people its requests' senders are.
    people: People,
    /// How many requests it was sent.
    sent: usize,
    log: Arc<InProcessLog>,
    herdr: FakeHerdr,
    lfs: FakeLfs,
    /// What its process and the ones that process came from are, if not the test's own.
    procs: Option<(FakeProcs, Process)>,
    requests: Requests,
}

impl Laptop {
    fn new(private: Private) -> Laptop {
        Laptop::with_repo(private, "repo")
    }

    /// One whose alpha and delta have their repo at `repo` in its folder.
    fn with_repo(private: Private, repo: &str) -> Laptop {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let repo = root.path().join(repo);
        let Private { herd, member } = private;
        let named = format!("{herd} and {member}");
        let on_paths = |n: &str, paths: &str| (format!("cards/{n}"), format!("locks: {paths}\n"));
        let mut files = vec![
            (
                ".gitattributes".to_string(),
                "*.unity lockable\n".to_string(),
            ),
            ("tasks".into(), tasks(private)),
            ("notes".into(), format!("seen {named}\n")),
            on_paths("31", "a.unity"),
            on_paths("32", "b.unity"),
            on_paths("33", "c.unity"),
            on_paths("34", &format!("/{named}")),
            on_paths("35", &format!("art/{member}")),
        ];
        files.extend(["a.unity", "b.unity", "c.unity"].map(|f| (f.into(), String::new())));
        files.extend(["7", "21", "24", "36"].map(|n| (format!("cards/{n}"), "none\n".into())));
        let files: Vec<(&str, &str)> = files.iter().map(|(f, t)| (&**f, &**t)).collect();
        std::fs::create_dir_all(&repo).unwrap();
        commit_files(&repo, &files);
        git(&repo, &["remote", "add", "origin", repo.to_str().unwrap()]).unwrap();
        git(&repo, &["fetch", "--quiet", "origin"]).unwrap();

        std::fs::create_dir_all(home.join("herds")).unwrap();
        let shares = "authority = \"https://cloud.example:443\"\nhost = \"laptop\"\n\
                      [shared]\nalpha = true\ndelta = true\n";
        std::fs::write(home.join("config.toml"), shares).unwrap();
        let on_repo = format!("repo = {:?}\n", repo.to_str().unwrap());
        let alpha = format!(
            "{on_repo}workspace = \"desk\"\nshepherd = \"ops-2\"\n\
             [template.pr]\nparams = [\"n\"]\nname = \"pr-{{n}}\"\nbranch = \"pr-{{n}}\"\n\
             prompt = \"review {{n}}\"\nlocks = \"cat cards/{{n}}\"\n\
             done = \"cat notes >&2; exit 3\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"cat notes >&2; cat tasks\"\nmax = 9\n"
        );
        for (name, text) in [("alpha", &alpha), ("delta", &on_repo), (herd, &on_repo)] {
            std::fs::write(home.join(format!("herds/{name}.toml")), text).unwrap();
        }

        let checked_out = |branch: &str, folder: &str| -> PathBuf {
            let worktree = root.path().join(folder).join(branch);
            let args = ["worktree", "add", "--quiet", "-b", branch];
            git(&repo, &[&args[..], &[worktree.to_str().unwrap()]].concat()).unwrap();
            worktree
        };
        let theirs = checked_out("pr-21", herd);
        let deltas = checked_out("pr-24", "delta");
        let herdr = FakeHerdr::new(&[("w9", "desk")]);
        let pane = herdr.add_tab("w9", member, &repo, false);
        let own_pane = herdr.add_tab("w9", "dl-4", &repo, false);
        let herdr = herdr.with_live_agent(Some(member), None, &pane);
        let mut stores = EmbeddedAuthority::at(&home);
        for (name, of, host, worktree, retired) in [
            ("pr-9", "alpha", "laptop", None, false),
            ("pr-8", "alpha", "desk", None, false),
            ("dl-4", "delta", "laptop", Some(&deltas), false),
            (member, herd, "laptop", Some(&theirs), false),
            ("pr-7", herd, "laptop", None, true),
        ] {
            let pane = if name == "dl-4" { &own_pane } else { &pane };
            let record = json!({
                "name": name, "pane_id": pane, "session_id": null, "repo": repo,
                "worktree": worktree, "workspace": "w9", "prompt": null, "prompt_sent": true,
                "created": "2026-12-19T00:00:00Z", "herd": of, "host": host,
                "retired": retired, "socket": FAKE_SOCKET, "template": "pr", "params": {"n": "9"},
            });
            let record = serde_json::from_value(record).unwrap();
            stores.ledger_mut().record(record).unwrap();
        }

        let lfs = FakeLfs::new("https://git.example/app");
        let ours = lfs.as_user("me");
        let at = SystemTime::UNIX_EPOCH;
        for (path, of, name) in [("a.unity", herd, member), ("b.unity", "delta", "dl-4")] {
            let taker = Taker {
                herd: of,
                member: name,
            };
            let taken = crate::lfs_lock::take_all(&ours, &home, &[path.into()], taker, at).unwrap();
            assert!(matches!(taken, Taking::Taken(_)), "{taken:?}");
        }
        lfs.as_user(herd).lock("c.unity").unwrap();

        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        for (herd, text) in [("alpha", &alpha), ("delta", &on_repo)] {
            let defined = json!({"kind": "herd.defined", "definition": text, "prompts": {}});
            log.append(herd, "laptop-adopt-1", defined).unwrap();
        }
        let sharing = Sharing {
            config_dir: home.clone(),
            state: home.clone(),
            url: "https://cloud.example:443".into(),
            key: [3; 32],
            device: "laptop".into(),
            hosted: None,
            serving: None,
        };
        let requests = Requests::new(Writer::Device("laptop".into()), Some(home.join("places")))
            .sharing(Some(sharing));
        let mut laptop = Laptop {
            root,
            people: People::Remote,
            sent: 0,
            log,
            herdr,
            lfs,
            procs: None,
            requests,
        };
        laptop.pass();
        laptop
    }

    /// Its state and config folder.
    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn stores(&self) -> EmbeddedAuthority {
        EmbeddedAuthority::at(&self.home())
    }

    /// Changes alpha's file as `edit` does.
    fn redefine(&self, edit: impl FnOnce(String) -> String) {
        let file = self.home().join("herds/alpha.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(file, edit(text)).unwrap();
    }

    /// Has it answer from the session of the lead with `settings`.
    fn run_by_lead(&mut self, settings: &Path) {
        let mut procs = FakeProcs::pane();
        procs.set_cmdline(30, &["claude", "--settings", settings.to_str().unwrap()]);
        procs.add(40, "/usr/bin/loopherd", 30, 400);
        let process = Process {
            pid: 40,
            start: 400,
        };
        self.procs = Some((procs, process));
    }

    /// Has alpha's source print `lines`.
    fn queue(&self, lines: &str) {
        std::fs::write(self.root.path().join("repo/tasks"), lines).unwrap();
    }

    fn pass(&mut self) {
        let paths = Paths::under(&self.home());
        let ours = self.lfs.as_user("me");
        let mut desk = Desk {
            lfs: &ours,
            ..crate::test_fakes::desk(self.stores(), &paths, &self.herdr, self.people)
        };
        if let Some((procs, process)) = &self.procs {
            (desk.procs, desk.process) = (procs, *process);
        }
        let failed = self.requests.pass(&*self.log, &desk);
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// The code and message each of `asked` in alpha's log is answered with,
    /// with the laptop's folder as `<root>` and every time as `<time>`.
    fn answers(&mut self, asked: &[Value]) -> Vec<(i64, String)> {
        for request in asked {
            let mut request = request.clone();
            request["kind"] = json!("request");
            if request["actor"].is_null() {
                request["actor"] = from("desk");
            }
            self.sent += 1;
            let id = format!("desk:{}", self.sent);
            self.log.append("alpha", &id, request).unwrap();
        }
        self.pass();
        let events = self.log.read_after("alpha", 0).unwrap().into_iter();
        let answers: Vec<(i64, String)> = events
            .filter(|e| e.body["kind"] == "request.done")
            .map(|e| {
                let message = e.body["message"].as_str().unwrap();
                let message = message.replace(self.root.path().to_str().unwrap(), "<root>");
                (e.body["code"].as_i64().unwrap(), without_times(&message))
            })
            .collect();
        assert_eq!(answers.len(), self.sent, "{answers:#?}");
        answers[answers.len() - asked.len()..].to_vec()
    }

    fn answer(&mut self, asked: Value) -> (i64, String) {
        self.answers(&[asked]).remove(0)
    }
}

fn from(device: &str) -> Value {
    json!({"person": "p-olive", "device": device, "role": "owner"})
}

fn without_times(text: &str) -> String {
    const LEN: usize = "2026-12-19T00:00:00Z".len();
    let (mut out, mut left) = (String::new(), text);
    while let Some(next) = left.chars().next() {
        let time = left.get(..LEN);
        let (said, len) = match time.is_some_and(|t| humantime::parse_rfc3339(t).is_ok()) {
            true => ("<time>", LEN),
            false => (&left[..next.len_utf8()], next.len_utf8()),
        };
        out += said;
        left = &left[len..];
    }
    out
}

fn feed(dry_run: bool) -> Value {
    json!({"verb": "feed", "dry_run": dry_run, "ready_timeout": 1})
}

fn add(n: &str, dry_run: bool) -> Value {
    json!({"verb": "add", "template": "pr", "params": [n], "dry_run": dry_run, "ready_timeout": 1})
}

/// A request of each verb a sharing host runs, a feed first and last.
fn each_verb() -> Vec<Value> {
    let record = |name: &str, host: &str| {
        json!({
            "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": host,
        })
    };
    let entry = json!({"at": "2026-12-19T00:00:00Z", "kind": "note", "text": "hi"});
    vec![
        feed(true),
        json!({"verb": "herd_get", "key": "repo"}),
        json!({"verb": "herd_get", "key": "template.none"}),
        json!({"verb": "pause", "reason": "lunch"}),
        feed(false),
        json!({"verb": "resume"}),
        feed(false),
        json!({"verb": "mark_read"}),
        json!({"verb": "reserve", "member": "pr-50", "card": "50"}),
        json!({"verb": "reserve", "member": "pr-9", "card": "9"}),
        json!({"verb": "shepherd_tell", "text": "hi"}),
        json!({"verb": "shepherd_withdraw", "seq": 3}),
        json!({"verb": "shepherd_claim", "seq": 3, "shepherd": "ops-2"}),
        json!({"verb": "shepherd_reply", "seq": 3, "shepherd": "ops-2", "text": "hi"}),
        json!({"verb": "member_set", "member": "pr-8", "record": record("pr-8", "desk")}),
        json!({"verb": "member_set", "member": "pr-9", "record": record("pr-9", "desk")}),
        json!({"verb": "member_set", "member": "dl-4", "record": record("dl-4", "desk")}),
        json!({"verb": "mailbox_append", "member": "pr-8", "index": 4, "entry": entry}),
        json!({"verb": "mark_set", "member": "pr-8", "mark": "../x", "text": "1"}),
        json!({"verb": "mark_removed", "member": "pr-9", "mark": "seen"}),
        json!({"verb": "handoff_written", "member": "pr-8", "written_at": "2026-12-19T00:00:00Z"}),
        json!({"verb": "handoff_set_aside", "member": "dl-4"}),
        json!({"verb": "pane_state", "member": "pr-5", "state": "idle"}),
        add("7", true),
        add("7", false),
        add("21", true),
        add("21", false),
        json!({"verb": "tell", "member": "pr-9", "text": "rebase"}),
        json!({"verb": "note", "member": "pr-9", "text": "done"}),
        json!({"verb": "restart", "member": "pr-9", "force": true}),
        json!({"verb": "member_removed", "member": "pr-8"}),
        feed(false),
        json!({"verb": "retire", "member": "pr-9", "close": true, "force": true}),
        json!({"verb": "release", "member": "pr-9", "keep_branch": false, "drop_branch": false}),
        json!({"verb": "reap", "member": "pr-9", "outcome": "merged"}),
    ]
}

#[test]
fn an_answer_about_a_shared_herd_is_the_same_whatever_a_private_one_is_called() {
    let asked = each_verb();
    let verbs: BTreeSet<&str> = asked.iter().map(|a| a["verb"].as_str().unwrap()).collect();
    let others = [
        "feed",
        "pause",
        "resume",
        "mark_read",
        "reserve",
        requests::HERD_GET,
    ];
    let all = (requests::MEMBER_HOST_VERBS.into_iter())
        .chain(requests::HOST_VERBS)
        .chain(requests::SHEPHERD_VERBS)
        .chain(others);
    assert_eq!(verbs, all.collect());
    let answers = |private: Private| Laptop::new(private).answers(&asked);
    let expected = answers(TOPSECRET);
    let members = ORDINARY.iter().cycle().skip(1);
    let private = (ORDINARY.iter().zip(members)).map(|(herd, member)| Private { herd, member });
    let mut told = vec![];
    for private in private {
        for ((request, said), expected) in asked.iter().zip(answers(private)).zip(&expected) {
            let differs = |(a, b): &(&str, &str)| a != b;
            let lines = said.1.lines().zip(expected.1.lines()).filter(differs);
            told.extend(
                lines.map(|(a, b)| format!("{private:?} {}: {a}\n  not: {b}", request["verb"])),
            );
            assert_eq!(said.0, expected.0, "{private:?}: {request}");
        }
    }
    assert!(told.is_empty(), "{}", told.join("\n"));
}

#[test]
fn on_the_old_form_an_answer_cuts_what_it_would_with_the_published_herds_listed() {
    let listed = Laptop::new(TOPSECRET).answers(&each_verb());
    let mut laptop = Laptop::new(TOPSECRET);
    let home = laptop.home();
    let old_form = "host = \"laptop\"\n[authority]\nurl = \"https://cloud.example:443\"\n";
    std::fs::write(home.join("config.toml"), old_form).unwrap();
    let sharing = Sharing {
        config_dir: home.clone(),
        state: home.clone(),
        url: "https://cloud.example:443".into(),
        key: [3; 32],
        device: "laptop".into(),
        hosted: Some(Arc::new(crate::share::Hosting::new(
            home.join("config.toml"),
            "https://cloud.example:443".into(),
            ["alpha", "delta"].map(String::from).into(),
        ))),
        serving: None,
    };
    laptop.requests = Requests::new(Writer::Device("laptop".into()), Some(home.join("places")))
        .sharing(Some(sharing));

    let answers = laptop.answers(&each_verb());

    assert_eq!(answers, listed);
    let said = format!("{answers:?}");
    assert!(said.contains("[private]"), "{said}");
    assert!(
        !said.contains("topsecret") && !said.contains("my-1"),
        "{said}"
    );
}

#[test]
fn a_feeds_answer_names_the_other_shared_herds_member_but_no_private_one() {
    let mut laptop = Laptop::new(TOPSECRET);

    let answers = laptop.answers(&[feed(true), feed(false), feed(false)]);

    for said in [
        "source: seen [private] and [private]",
        "warning: check failed pr-9: exit 3: seen [private] and [private]",
        "skipped: exists [private]",
        "skipped: pr-21's worktree <root>/[private]/pr-21 is in use by [private]",
        "skipped: pr-24's worktree <root>/delta/pr-24 is in use by dl-4",
        "would add pr-36 (template pr)",
        "error: 37 [private] [private]: template pr takes 1 param (n), got 3",
    ] {
        assert!(
            answers[0].1.contains(said),
            "{said:?} isn't in {}",
            answers[0].1
        );
    }
    for said in [
        "skipped: pr-31 waits on a lock: a.unity is held by [private] since",
        "skipped: pr-32 waits on a lock: b.unity is held by delta/dl-4 since",
        "skipped: pr-33 waits on a lock: c.unity is held by [private] since",
        "warning: 34: malformed locks line: locks: /[private] and [private]; skipped",
        "warning: 35: art/[private] names no path .gitattributes marks lockable; skipped",
    ] {
        assert!(
            answers[1].1.contains(said),
            "{said:?} isn't in {}",
            answers[1].1
        );
    }
    let waits = answers[2].1.matches(" waits on a lock: ").count();
    assert_eq!(waits, 3, "{}", answers[2].1);
    for (_, said) in &answers {
        assert!(
            !said.contains("topsecret") && !said.contains("my-1"),
            "{said}"
        );
    }
}

#[test]
fn a_queue_that_cant_be_run_names_nothing_private_in_its_answer() {
    let mut laptop = Laptop::new(TOPSECRET);
    std::fs::write(laptop.root.path().join("repo/tasks"), "topsecret 7\n").unwrap();
    laptop.redefine(|text| text.replace("template = \"pr\"\n", "templates = [\"pr\"]\n"));
    let (_, routed) = laptop.answer(feed(true));
    let bad = "error: [private] 7: the queue has no template [private] (it has: pr)";
    assert!(routed.contains(bad), "{routed}");

    // This process took the private member's after_merge on, for a herd shared until lately.
    let process = crate::test_fakes::desk(
        laptop.stores(),
        &Paths::under(&laptop.home()),
        &laptop.herdr,
        People::Remote,
    )
    .process;
    let mut stores = laptop.stores();
    let owned = &mut |record: &mut crate::ledger::AgentRecord| {
        record.after_merge = Some(crate::ledger::AfterMerge::Pending { owner: process });
        Ok(())
    };
    stores.ledger_mut().update("my-1", owned).unwrap();
    laptop.redefine(|text| text.replace("cat notes >&2; cat tasks", "cat notes >&2; exit 4"));
    let failed = laptop.answer(feed(false));
    assert_eq!(failed.0, 1);
    for said in [
        "after_merge [private]: interrupted",
        "failed (exit status: 4): seen [private] and [private]",
    ] {
        assert!(failed.1.contains(said), "{said:?} isn't in {}", failed.1);
    }
}

#[test]
fn a_feed_that_panics_doesnt_say_what_the_panic_did() {
    let mut laptop = Laptop::new(TOPSECRET);
    laptop.herdr.on_prompt = Some(Box::new(|_| panic!("topsecret")));

    let (code, said) = laptop.answer(feed(false));

    assert_eq!(code, 1);
    let why = "the feed panicked: the machine's stderr says why";
    assert!(said.contains(why) && !said.contains("topsecret"), "{said}");
}

/// A private herd may be called what a shared herd's member, a host or a
/// shepherd is, and then its name is no secret there.
#[test]
fn an_answer_keeps_a_name_its_readers_know_from_elsewhere_whatever_a_private_herd_is_called() {
    let answers = |herd: &str, asked: &[Value]| {
        let mut laptop = Laptop::new(Private { herd, ..TOPSECRET });
        let at = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
        let held = json!({"kind": "reservation", "member": "pr-60", "card": "60", "host": "tower-2", "at": at});
        laptop.log.append("delta", "tower-2:1", held).unwrap();
        laptop.answers(asked)
    };
    for (herd, said) in [
        ("pr-9", "check failed pr-9: "),
        ("dl-4", "is in use by dl-4"),
        ("pr-36", "would add pr-36 (template pr)"),
        ("pr-31", "would add pr-31 (template pr)"),
    ] {
        let answer = &answers(herd, &[feed(true)])[0].1;
        assert!(answer.contains(said), "{said:?} isn't in {answer}");
    }

    let reserve = |member: &str| json!({"verb": "reserve", "member": member, "card": "60"});
    let refused = &answers("tower-2", &[reserve("pr-60")])[0].1;
    let holder = requests::holder_named("pr-60", refused).unwrap();
    assert!(holder.starts_with("tower-2"), "{refused}");
    let mut granted = reserve("pr-61");
    granted["actor"] = from("phone-3");
    let granted = &answers("phone-3", &[granted])[0].1;
    assert_eq!(granted, "reserved pr-61 for phone-3");

    let mut laptop = Laptop::new(Private {
        herd: "pr-36",
        ..TOPSECRET
    });
    laptop.redefine(|text| text.replace("max = 9", "max = 1"));
    let (_, full) = laptop.answer(feed(true));
    assert!(full.contains("skipped: no slot pr-36"), "{full}");
}

/// A grant kept here that no log has: its holder is named, whatever a private herd is called.
#[test]
fn an_answer_names_who_holds_a_name_granted_on_this_machine() {
    for herd in ["topsecret", "tower-2", "laptop"] {
        let mut laptop = Laptop::new(Private { herd, ..TOPSECRET });
        let grants = crate::grants::Grants::new(&laptop.home(), "https://cloud.example:443");
        let stores = laptop.stores();
        let kept = json!({"url": "https://cloud.example:443", "herds": {"delta": {}}});
        let authority = laptop.home().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("grants.json"), kept.to_string()).unwrap();
        for (member, asks) in [
            ("pr-60", crate::grants::Asks::ThisFeed("laptop")),
            ("pr-36", crate::grants::Asks::ThisFeed("tower-2")),
        ] {
            let now = SystemTime::now();
            let taken = grants.take(stores.ledger(), "delta", member, "60", asks, now);
            assert!(taken.unwrap().is_ok());
        }

        let refused = laptop.answer(json!({"verb": "reserve", "member": "pr-60", "card": "60"}));
        let fed = laptop.answer(feed(false));

        assert_eq!(refused, (2, "refused: pr-60 is reserved by laptop".into()));
        let skipped = "skipped pr-36: reserved by tower-2";
        assert!(fed.1.contains(skipped), "{}", fed.1);
        assert!(!fed.1.contains("topsecret"), "{}", fed.1);
    }
}

#[test]
fn a_shepherds_answers_keep_its_name_its_keepers_and_the_host_that_read_it() {
    for herd in ["shepherd-ops-2", "olive-3", "phone-3"] {
        let mut laptop = Laptop::new(Private { herd, ..TOPSECRET });
        laptop.people = People::Local;
        let authority = laptop.home().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        let people = json!({"people": [
            {"id": "p-olive", "name": "olive-3", "role": "owner"},
            {"id": "p-bob", "name": "bob", "role": "operator"},
        ]});
        std::fs::write(authority.join("devices.json"), people.to_string()).unwrap();
        let (_, waits) = laptop.answer(json!({"verb": "shepherd_tell", "text": "hi"}));
        assert_eq!(waits, "waiting for shepherd-ops-2");
        // The remote authority logs the message itself.
        let sent = json!({
            "kind": crate::shepherd_mail::SENT, "text": "hi", "about": null,
            "from": "olive-3", "at": "2026-12-19T00:00:00Z",
        });
        laptop.log.append("alpha", "authority:1", sent).unwrap();
        let state = laptop.log.snapshot("alpha").unwrap().state;
        let seq = crate::shepherd_mail::messages(&state)[0].seq;
        let claim = |device: &str, person: &str, shepherd: &str| {
            json!({
                "verb": "shepherd_claim", "seq": seq, "shepherd": shepherd,
                "actor": {"person": person, "device": device, "role": "owner"},
            })
        };

        let told = laptop.answers(&[
            claim("phone-3", "p-bob", "ops-2"),
            claim("phone-3", "p-olive", "ops"),
            claim("phone-3", "p-olive", "shepherd-ops-2"),
            claim("tower", "p-olive", "shepherd-ops-2"),
        ]);

        let told: Vec<&str> = told.iter().map(|(_, said)| &**said).collect();
        let keeps = "refused: olive-3 keeps alpha, ";
        assert!(told[0].starts_with(keeps), "{told:?}");
        assert_eq!(told[1], "refused: alpha is shepherd-ops-2's, not ops's");
        assert_eq!(told[2], format!("claimed alpha/{seq} for phone-3"));
        let read = format!("refused: alpha/{seq} was read on phone-3");
        assert_eq!(told[3], read);
    }
}

#[test]
fn a_herd_gets_value_is_never_cut() {
    let mut laptop = Laptop::with_repo(TOPSECRET, "src/topsecret");
    let theirs = laptop.root.path().join("topsecret/pr-21");
    let beside = format!("see {} and my-1", theirs.display());
    laptop.redefine(|text| text.replace("review {n}", &beside));

    let got = laptop.answers(
        &["repo", "template.pr.prompt", "template.my-1"]
            .map(|key| json!({"verb": "herd_get", "key": key})),
    );

    assert_eq!(
        got,
        [
            (0, "\"<root>/src/topsecret\"".to_string()),
            (0, "\"see <root>/topsecret/pr-21 and my-1\"".to_string()),
            (1, "template.my-1 is not set in alpha".to_string()),
        ]
    );
}

#[test]
fn an_answer_shows_the_repo_a_shared_herds_file_names_and_the_words_of_its_prompt() {
    let mut laptop = Laptop::with_repo(TOPSECRET, "src/topsecret");
    let mut stores = laptop.stores();
    for name in ["pr-8", "pr-9", "dl-4"] {
        stores.ledger_mut().remove(name).unwrap();
    }
    laptop.redefine(|text| text.replace("review {n}", "review {n} as my-1 does"));

    let (code, said) = laptop.answer(add("36", true));

    assert_eq!(code, 0, "{said}");
    let worktree = "worktree <root>/src/topsecret-worktrees/pr-36";
    assert!(said.contains(worktree), "{said}");
    assert!(said.contains("review 36 as my-1 does"), "{said}");
}

#[test]
fn an_answer_about_a_new_member_shows_its_name_whoever_had_it() {
    for herd in ["topsecret", "pr-7", "pr-36"] {
        let mut laptop = Laptop::new(Private { herd, ..TOPSECRET });
        for n in ["7", "36"] {
            let (code, said) = laptop.answer(add(n, true));
            assert_eq!(code, 0, "{said}");
            let named =
                format!("name pr-{n}\nbranch pr-{n}\nworktree <root>/repo-worktrees/pr-{n}\n");
            assert!(said.starts_with(&named), "{herd}: {said}");
        }
    }
    let mut laptop = Laptop::new(Private {
        member: "pr-77",
        ..TOPSECRET
    });
    let (_, taken) = laptop.answer(add("77", false));
    assert!(taken.contains("pr-77 is already a live agent"), "{taken}");
    assert!(!taken.contains("topsecret"), "{taken}");
}

#[test]
fn a_name_its_sender_typed_for_a_key_or_a_shepherd_stays_in_the_refusal() {
    let mut laptop = Laptop::new(TOPSECRET);
    let (_, unset) = laptop.answer(json!({"verb": "herd_get", "key": "template.my-1"}));
    assert_eq!(unset, "template.my-1 is not set in alpha");

    laptop.people = People::Local;
    let authority = laptop.home().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let people = json!({"people": [{"id": "p-olive", "name": "olive", "role": "owner"}]});
    std::fs::write(authority.join("devices.json"), people.to_string()).unwrap();
    for verb in ["shepherd_claim", "shepherd_reply"] {
        let asked = json!({"verb": verb, "seq": 1, "shepherd": "my-1", "text": "hi"});
        let (_, said) = laptop.answer(asked);
        assert_eq!(said, "refused: alpha is shepherd-ops-2's, not my-1's");
    }
}

#[test]
fn a_shared_herd_that_is_a_default_too_is_named_and_a_private_one_isnt() {
    for (defaults, said) in [
        (["delta", "alpha"], "default: herd delta also sets"),
        (["topsecret", "alpha"], "default: herd [private] also sets"),
    ] {
        let mut laptop = Laptop::new(TOPSECRET);
        for herd in defaults {
            let file = laptop.home().join(format!("herds/{herd}.toml"));
            let text = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, format!("default = true\n{text}")).unwrap();
        }

        let (code, answer) = laptop.answer(feed(true));

        assert_eq!(code, 1);
        assert!(answer.contains(said), "{answer}");
    }
}

#[test]
fn what_a_requests_verb_reads_stays_in_its_answer_and_what_it_doesnt_is_no_excuse() {
    let mut record = json!({
        "name": "my-1", "pane_id": "w1:p1", "session_id": null, "repo": "/r",
        "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
        "created": "2026-12-19T00:00:00Z", "herd": "alpha", "host": "desk",
    });
    let misnamed = json!({"verb": "member_set", "member": "pr-5", "record": record});
    record["name"] = json!("pr-5");
    record["host"] = json!("my-1");
    let elsewhere = json!({"verb": "member_set", "member": "pr-5", "record": record});
    let mut laptop = Laptop::new(TOPSECRET);

    let told = laptop.answers(&[
        json!({"verb": "pause", "reason": "for my-1"}),
        json!({"verb": "pause", "reason": null}),
        json!({"verb": "resume"}),
        json!({"verb": "reserve", "member": "my-1", "card": "1"}),
        misnamed,
        elsewhere,
        json!({"verb": "mark_removed", "member": "pr-8", "mark": "my-1/x"}),
        json!({"verb": "handoff_set_aside", "member": "my-1"}),
        json!({"verb": "reap", "member": "pr-9", "outcome": "my-1"}),
        json!({"verb": "my-1"}),
        json!({
            "verb": "feed", "dry_run": true, "ready_timeout": 1,
            "text": "topsecret", "member": "my-1", "reason": "my-1", "params": ["my-1"],
        }),
    ]);

    let told: Vec<&str> = told.iter().map(|(_, said)| &**said).collect();
    assert_eq!(told[0], "alpha now paused since <time> — for my-1");
    assert_eq!(told[1], "alpha already paused since <time> — for my-1");
    assert_eq!(told[3], "refused: my-1 is reserved by laptop");
    assert_eq!(told[4], "refused: the record names my-1, not pr-5");
    assert_eq!(told[5], "refused: pr-5's record runs on my-1, not desk");
    assert_eq!(told[6], "refused: \"my-1/x\" isn't a mark name");
    assert_eq!(told[7], "refused: my-1 isn't a member of herd alpha");
    assert!(told[8].ends_with("not \"my-1\""), "{}", told[8]);
    assert!(told[9].ends_with("not \"my-1\""), "{}", told[9]);
    assert!(told[10].contains("is in use by [private]"), "{}", told[10]);
}

#[test]
fn a_feed_run_from_a_private_leads_session_doesnt_name_that_lead() {
    let mut laptop = Laptop::new(TOPSECRET);
    laptop.redefine(|text| text.replace("cat notes >&2; exit 3", "true"));
    let mut lead = laptop.stores().ledger().entries().unwrap()["my-1"].clone();
    lead.name = "lead-topsecret".into();
    lead.role = Some(crate::ledger::Role::Lead);
    laptop.stores().ledger_mut().record(lead).unwrap();
    let sandbox = laptop.home().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();
    laptop.run_by_lead(&sandbox.join("lead-topsecret.json"));
    let kept = sandbox.join("lead-topsecret.lead.json");

    std::fs::write(&kept, r#"{"herd": "topsecret", "args": []}"#).unwrap();
    let (_, refused) = laptop.answer(feed(false));
    std::fs::write(&kept, "not json").unwrap();
    let (_, unparsed) = laptop.answer(feed(false));
    std::fs::remove_file(&kept).unwrap();
    std::fs::create_dir(&kept).unwrap();
    let (_, unread) = laptop.answer(feed(false));
    // Another config dir's lead, which this ledger knows nothing of.
    let elsewhere = laptop.root.path().join("lead-other/sandbox");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("lead-other.lead.json"), "{}").unwrap();
    laptop.run_by_lead(&elsewhere.join("lead-other.json"));
    let (_, others) = laptop.answer(feed(false));

    for (answer, said) in [
        (
            refused,
            "error: retire pr-9: error: refused: pr-9 isn't a member of [private]'s herd, and \
             [private] runs this loopherd",
        ),
        (unparsed, "parse <root>/home/sandbox/[private].lead.json: "),
        (unread, "read <root>/home/sandbox/[private].lead.json: "),
        (
            others,
            "refused: an ancestor Claude runs a lead from another config dir, not from this \
             loopherd's config dir <root>/home",
        ),
    ] {
        assert!(answer.contains(said), "{said:?} isn't in {answer}");
        for name in ["lead-topsecret", "lead-other"] {
            assert!(!answer.contains(name), "{answer}");
        }
    }
}

#[test]
fn a_refused_queue_line_is_cut_in_its_own_error_too_and_what_an_adds_sender_typed_isnt() {
    let rule = "a param in a name, branch or worktree must match";
    let mut laptop = Laptop::new(TOPSECRET);
    laptop.queue("topsecret/7\n");
    let (_, param) = laptop.answer(feed(true));
    let said = format!("error: [private]/7: template pr: param n is \"[private]/7\"; {rule}");
    assert!(param.contains(&said), "{param}");
    let (_, typed) = laptop.answer(add("topsecret/7", true));
    let said = format!("template pr: param n is \"topsecret/7\"; {rule}");
    assert!(typed.contains(&said), "{typed}");

    laptop.redefine(|text| text.replace("name = \"pr-{n}\"", "name = \"{n}\""));
    laptop.queue("topsecret.x\n");
    let (_, name) = laptop.answer(feed(true));
    let said = "error: [private].x: name: \"[private].x\" must match [a-z]";
    assert!(name.contains(said), "{name}");
    let (_, typed) = laptop.answer(add("topsecret.x", false));
    assert!(
        typed.contains("\"topsecret.x\" must match [a-z]"),
        "{typed}"
    );
}

#[test]
fn an_error_starting_a_queue_lines_member_doesnt_show_the_name_the_line_held() {
    let mut laptop = Laptop::new(TOPSECRET);
    laptop.queue("topsecret\n");
    let (_, unlocked) = laptop.answer(feed(true));
    let said = "error: [private]: locks: \"cat cards/'[private]'\" failed (exit status: 1): cat: ";
    assert!(unlocked.contains(said), "{unlocked}");
    assert!(!unlocked.contains("topsecret"), "{unlocked}");

    for checkout in ["branch", "worktree"] {
        let mut laptop = Laptop::new(TOPSECRET);
        laptop.queue("topsecret\n");
        laptop.redefine(|text| {
            text.replace("branch = \"pr-{n}\"", &format!("{checkout} = \"{{n}}\""))
                .replace("name = \"pr-{n}\"", "name = \"pr-x\"")
                .replace("locks = \"cat cards/{n}\"\n", "")
        });
        let repo = laptop.root.path().join("repo");
        let there = laptop.root.path().join("repo-worktrees/topsecret");
        let at = there.to_str().unwrap();
        let why = match checkout {
            // A clone made for this repo while it had another origin.
            "branch" => {
                git(&repo, &["clone", "--quiet", ".", at]).unwrap();
                let main = repo.canonicalize().unwrap();
                let marker = ["loopherd.checkout", main.to_str().unwrap()];
                git(&there, &[&["config"][..], &marker].concat()).unwrap();
                let moved = ["remote", "set-url", "origin", "https://git.example/old"];
                git(&there, &moved).unwrap();
                "is a clone of https://git.example/old, not of origin "
            }
            _ => {
                git(&repo, &["worktree", "add", "--quiet", "-b", "old", at]).unwrap();
                std::fs::write(there.join("a.unity"), "changed").unwrap();
                "has commits or changes not on origin/"
            }
        };

        let (_, refused) = laptop.answer(feed(false));

        let said = format!("error: [private]: worktree: <root>/repo-worktrees/[private] {why}");
        assert!(refused.contains(&said), "{said:?} isn't in {refused}");
        assert!(!refused.contains("topsecret"), "{refused}");

        // Claude's trust in the new clone can't be written.
        let args = ["worktree", "remove", "--force", at];
        match checkout {
            "branch" => std::fs::remove_dir_all(&there).unwrap(),
            _ => drop(git(&repo, &args).unwrap()),
        }
        std::fs::write(Paths::under(&laptop.home()).claude_json, "not json").unwrap();
        let (_, untrusted) = laptop.answer(feed(false));
        let said =
            "not started: [private]: its trust in <root>/repo-worktrees/[private] can't be written";
        assert!(untrusted.contains(said), "{said:?} isn't in {untrusted}");
        assert!(!untrusted.contains("topsecret"), "{untrusted}");
    }
}

#[test]
fn a_private_lead_with_no_record_in_the_ledger_is_not_named() {
    let mut laptop = Laptop::new(Private {
        herd: "hush",
        ..TOPSECRET
    });
    laptop.redefine(|text| text.replace("cat notes >&2; exit 3", "true"));
    // pr-9, which is done, in the worktree that lead would have.
    let mut member = laptop.stores().ledger().entries().unwrap()["pr-9"].clone();
    member.worktree = Some(laptop.root.path().join("repo-worktrees/lead-hush"));
    laptop.stores().ledger_mut().remove("pr-9").unwrap();
    laptop.stores().ledger_mut().record(member).unwrap();
    let sandbox = laptop.home().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();
    let kept = sandbox.join("lead-hush.lead.json");
    std::fs::write(&kept, r#"{"herd": "hush", "args": []}"#).unwrap();
    let (_, taken) = laptop.answer(feed(false));
    assert!(taken.contains("names lead [private]'s worktree"), "{taken}");

    laptop.run_by_lead(&sandbox.join("lead-hush.json"));
    std::fs::write(&kept, "not json").unwrap();
    let (_, unparsed) = laptop.answer(feed(false));
    let said = "parse <root>/home/sandbox/[private].lead.json: ";
    assert!(unparsed.contains(said), "{unparsed}");

    // The path is the one pr-9's own record names.
    assert!(!taken.contains("lead lead-hush"), "{taken}");
    assert!(!unparsed.contains("hush"), "{unparsed}");
}

#[test]
fn a_private_name_a_queues_branch_ends_in_is_cut_from_its_worktrees_path() {
    let mut laptop = Laptop::new(TOPSECRET);
    laptop.queue("topsecret\n");
    laptop.redefine(|text| {
        text.replace("branch = \"pr-{n}\"", "branch = \"feat/{n}\"")
            .replace("name = \"pr-{n}\"", "name = \"pr-x\"")
            .replace("locks = \"cat cards/{n}\"\n", "")
    });
    let there = laptop.root.path().join("repo-worktrees/feat-topsecret");
    std::fs::create_dir_all(&there).unwrap();
    std::fs::write(there.join("x"), "not a worktree").unwrap();

    let (_, refused) = laptop.answer(feed(false));

    assert!(
        refused.contains("<root>/repo-worktrees/feat-[private]"),
        "{refused}"
    );
    assert!(!refused.contains("topsecret"), "{refused}");
}

#[test]
fn a_leads_record_with_a_value_of_the_wrong_type_isnt_quoted() {
    let mut laptop = Laptop::new(TOPSECRET);
    laptop.redefine(|text| text.replace("cat notes >&2; exit 3", "true"));
    let sandbox = laptop.home().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();
    laptop.run_by_lead(&sandbox.join("lead-topsecret.json"));
    let kept = sandbox.join("lead-topsecret.lead.json");
    std::fs::write(&kept, r#"{"herd": "topsecret", "args": "--topsecret"}"#).unwrap();

    let (_, unparsed) = laptop.answer(feed(false));

    let said = "parse <root>/home/sandbox/[private].lead.json: it isn't as loopherd writes it, at \
                line 1 column ";
    assert!(unparsed.contains(said), "{unparsed}");
    assert!(!unparsed.contains("topsecret"), "{unparsed}");
}
