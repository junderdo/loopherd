use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::client::{Certificate, RemoteLog};
use super::super::trust::{Trust, token_sha256};
use super::super::{Config, Running, start};
use super::phone_url;
use crate::herd_log::{Appended, Event, HerdLog, InProcessLog, LogError, Snapshot};
use crate::herd_state;

const TOKEN: &str = "tok-phone-0123456789";

struct Served {
    log: Arc<dyn HerdLog>,
    running: Running,
    dir: TempDir,
}

fn served() -> Served {
    served_from(Arc::new(InProcessLog::new(herd_state::fold)))
}

fn served_from(log: Arc<dyn HerdLog>) -> Served {
    served_keeping(log, |_| false)
}

/// Serves `log` on a machine that keeps the herds `private` says.
fn served_keeping(log: Arc<dyn HerdLog>, private: fn(&str) -> bool) -> Served {
    let dir = TempDir::new().unwrap();
    let authority = dir.path().join("authority");
    std::fs::create_dir_all(&authority).unwrap();
    let devices = json!({"devices": [{"name": "phone", "token_sha256": token_sha256(TOKEN)}]});
    std::fs::write(authority.join("devices.json"), devices.to_string()).unwrap();
    let running = start(Config {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        dir: authority,
        log: log.clone(),
        request_timeout: super::super::REQUEST_TIMEOUT,
        defines: Box::new(|_| Ok(false)),
        keeps_private: Box::new(move |herd| Ok(private(herd))),
    })
    .unwrap();
    Served { log, running, dir }
}

/// A log that notes how many events each read copied out of it.
struct CountingReads {
    log: InProcessLog,
    copied: Mutex<Vec<usize>>,
}

impl CountingReads {
    fn copied_by(&self, ask: impl FnOnce()) -> usize {
        self.copied.lock().unwrap().clear();
        ask();
        self.copied.lock().unwrap().iter().sum()
    }
}

impl HerdLog for CountingReads {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        self.log.append(herd, write_id, body)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        let events = self.log.read_after(herd, cursor)?;
        self.copied.lock().unwrap().push(events.len());
        Ok(events)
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

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }
}

fn http(served: &Served, method: &str, path: &str, token: Option<&str>, body: &str) -> Reply {
    let request = request_head(method, path, token, body) + body;
    exchange(served, |stream| {
        stream.write_all(request.as_bytes()).unwrap()
    })
}

fn request_head(method: &str, path: &str, token: Option<&str>, body: &str) -> String {
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    format!(
        "{method} {path} HTTP/1.1\r\nHost: phone\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
}

fn exchange(served: &Served, send: impl FnOnce(&mut dyn Write)) -> Reply {
    let remote = RemoteLog::new(
        served.running.addrs()[0].into(),
        Certificate::Pinned(served.running.fingerprint()),
        "",
    )
    .unwrap();
    let mut stream = remote.tls_stream().unwrap();
    send(&mut stream);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    Reply {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head: head.to_string(),
        body: body.to_string(),
    }
}

fn get(served: &Served, path: &str) -> Reply {
    http(served, "GET", path, Some(TOKEN), "")
}

fn post_request(served: &Served, herd: &str, write_id: &str, request: Value) -> Reply {
    let body = json!({"write_id": write_id, "request": request}).to_string();
    let path = format!("/v1/phone/herds/{herd}/requests");
    http(served, "POST", &path, Some(TOKEN), &body)
}

fn append(log: &dyn HerdLog, herd: &str, write_id: &str, body: Value) -> u64 {
    match log.append(herd, write_id, body).unwrap() {
        crate::herd_log::Appended::New(seq) | crate::herd_log::Appended::Duplicate(seq) => seq,
    }
}

fn herd_with_a_questioning_member(log: &dyn HerdLog) {
    let definition = "[queue]\ntemplate = \"card\"\nmax = 3\n";
    let events = [
        json!({"kind": "herd.defined", "definition": definition, "prompts": {}}),
        json!({"kind": "ledger.member_set", "member": "lh-1", "record": {"name": "lh-1", "pane_id": "w1:p2", "herd": "alpha"}}),
        json!({"kind": "ledger.member_set", "member": "lh-2", "record": {"name": "lh-2", "pane_id": "w1:p3", "herd": "alpha", "host": "laptop"}}),
        json!({"kind": "ledger.member_set", "member": "lh-0", "record": {"name": "lh-0", "pane_id": "w1:p1", "herd": "alpha", "retired": true}}),
        json!({"kind": "pane.state", "member": "lh-1", "state": "idle"}),
        json!({"kind": "pane.state", "member": "lh-2", "state": "working"}),
        json!({"kind": "mailbox.appended", "member": "lh-1", "index": 0, "entry": {"at": "2026-12-18T10:00:00Z", "kind": "done", "text": "built it"}}),
        json!({"kind": "mailbox.appended", "member": "lh-1", "index": 1, "entry": {"at": "2026-12-18T10:05:00Z", "kind": "question", "text": "merge or rebase?"}}),
        json!({"kind": "mailbox.appended", "member": "lh-1", "index": 2, "entry": {"at": "2026-12-18T10:06:00Z", "kind": "stop", "outcome": "finished"}}),
        json!({"kind": "paused.set", "since": "2026-12-18T11:00:00Z", "reason": "lunch"}),
    ];
    for (n, body) in events.into_iter().enumerate() {
        append(log, "alpha", &format!("authority:adopt-{}", n + 1), body);
    }
}

#[test]
fn a_private_herd_is_not_on_the_page_and_takes_no_request() {
    let log: Arc<dyn HerdLog> = Arc::new(InProcessLog::new(herd_state::fold));
    herd_with_a_questioning_member(&*log);
    let served = served_keeping(log, |herd| herd == "alpha");

    let state = get(&served, "/v1/phone/state").json();
    assert_eq!(state["herds"], json!([]), "{state}");
    assert!(!state.to_string().contains("alpha"), "{state}");
    let pause = json!({"verb": "pause"});
    assert_eq!(post_request(&served, "alpha", "p-1", pause).status, 404);
    let answer = get(&served, "/v1/phone/herds/alpha/requests/1");
    assert_eq!(answer.status, 404);
}

#[test]
fn the_page_is_served_without_a_token_and_holds_no_herd_data() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    for (path, kind) in [
        ("/phone", "text/html"),
        ("/phone.js", "text/javascript"),
        ("/phone.css", "text/css"),
    ] {
        let reply = http(&served, "GET", path, None, "");
        assert_eq!(reply.status, 200, "{path}");
        assert!(
            reply.head.contains(&format!("Content-Type: {kind}")),
            "{}",
            reply.head
        );
        assert!(
            reply
                .head
                .contains("Content-Security-Policy: default-src 'none'"),
            "{}",
            reply.head
        );
        assert!(!reply.body.contains("lh-1"), "{path}");
    }
}

#[test]
fn state_shows_each_herds_members_with_state_and_host_its_mailbox_and_queue() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let reply = get(&served, "/v1/phone/state");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let trust = Trust::at(served.dir.path().join("authority"));
    let owner = trust.people().unwrap().remove(0).person;
    assert_eq!(
        reply.json()["herds"],
        json!([{
            "name": "alpha",
            "shepherd": "shepherd",
            "keeper": {"id": owner.id, "name": owner.name, "mine": true},
            "shepherd_messages": [],
            "shepherd_replies": [],
            "paused": {"since": "2026-12-18T11:00:00Z", "reason": "lunch"},
            "queue": {"templates": ["card"], "max": 3},
            "members": [
                {"name": "lh-1", "state": "idle", "host": null, "question": "merge or rebase?", "question_id": "2026-12-18T10:05:00Z"},
                {"name": "lh-2", "state": "working", "host": "laptop", "question": null, "question_id": null},
            ],
            "mailbox": [
                {"member": "lh-1", "at": "2026-12-18T10:05:00Z", "kind": "question", "text": "merge or rebase?"},
                {"member": "lh-1", "at": "2026-12-18T10:00:00Z", "kind": "done", "text": "built it"},
            ],
        }])
    );
}

#[test]
fn state_shows_a_member_of_a_herd_another_device_publishes_on_that_device() {
    let served = served();
    let member = json!({"kind": "ledger.member_set", "member": "lh-1", "record": {"name": "lh-1", "pane_id": "w1:p2", "herd": "alpha"}});
    append(served.log.as_ref(), "alpha", "laptop-adopt-1", member);
    let reply = get(&served, "/v1/phone/state");
    let shown = &reply.json()["herds"][0]["members"][0];
    assert_eq!(shown["host"], "laptop", "{}", reply.body);
}

#[test]
fn a_state_or_answer_asked_again_copies_only_the_events_since_the_last() {
    let log = Arc::new(CountingReads {
        log: InProcessLog::new(herd_state::fold),
        copied: Mutex::default(),
    });
    let served = served_from(log.clone());
    herd_with_a_questioning_member(log.as_ref());
    let host_shown = || {
        let state = get(&served, "/v1/phone/state").json();
        state["herds"][0]["members"][0]["host"].clone()
    };
    assert_eq!(host_shown(), Value::Null);

    let unchanged = log.copied_by(|| assert_eq!(host_shown(), Value::Null));
    assert_eq!(unchanged, 0);

    let adopted = json!({"kind": "pane.state", "member": "lh-1", "state": "working"});
    append(log.as_ref(), "alpha", "desktop-adopt-1", adopted);
    let republished = log.copied_by(|| assert_eq!(host_shown(), json!("desktop")));
    assert_eq!(republished, 1);

    let request = json!({"kind": "request", "verb": "pause"});
    let seq = append(log.as_ref(), "alpha", "phone-1", request);
    let done = json!({"kind": "request.done", "request": seq, "code": 0, "message": "paused", "actor": {"device": "desktop"}});
    append(log.as_ref(), "alpha", &format!("desktop-done-{seq}"), done);
    let path = format!("/v1/phone/herds/alpha/requests/{seq}");
    get(&served, "/v1/phone/state");
    let answered = log.copied_by(|| {
        let answer = get(&served, &path).json();
        assert_eq!(answer["done"]["message"], "paused", "{answer}");
    });
    assert_eq!(answered, 1);
}

#[test]
fn a_question_whose_entry_was_cut_from_the_state_still_shows_until_it_is_answered() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let append = |index: usize, entry: Value| {
        let body =
            json!({"kind": "mailbox.appended", "member": "lh-1", "index": index, "entry": entry});
        let id = format!("authority:sync-cut-{index}");
        served.log.append("alpha", &id, body).unwrap();
    };
    let asked = || {
        let member = get(&served, "/v1/phone/state").json()["herds"][0]["members"][0].clone();
        (member["question"].clone(), member["question_id"].clone())
    };
    for index in 2..700 {
        append(
            index,
            json!({"at": "2026-12-18T10:06:00Z", "kind": "subagent-start"}),
        );
    }
    let state = served.log.snapshot("alpha").unwrap().state;
    assert_eq!(state["mailbox_cuts"]["lh-1"]["start"], 200);

    assert_eq!(
        asked(),
        (json!("merge or rebase?"), json!("2026-12-18T10:05:00Z"))
    );
    append(
        700,
        json!({"at": "2026-12-18T10:07:00Z", "kind": "answered"}),
    );
    assert_eq!(asked(), (Value::Null, Value::Null));
}

#[test]
fn a_question_answered_or_followed_by_a_restart_is_no_longer_shown() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let question = |served: &Served| {
        get(served, "/v1/phone/state").json()["herds"][0]["members"][0]["question"].clone()
    };
    assert_eq!(question(&served), json!("merge or rebase?"));
    for (n, entry) in [
        json!({"at": "2026-12-18T10:07:00Z", "kind": "answered"}),
        json!({"at": "2026-12-18T10:08:00Z", "kind": "question", "text": "squash?"}),
        json!({"at": "2026-12-18T10:09:00Z", "kind": "start"}),
    ]
    .into_iter()
    .enumerate()
    {
        let body =
            json!({"kind": "mailbox.appended", "member": "lh-1", "index": 3 + n, "entry": entry});
        append(
            served.log.as_ref(),
            "alpha",
            &format!("authority:sync-{n}"),
            body,
        );
        let expected = [Value::Null, json!("squash?"), Value::Null][n].clone();
        assert_eq!(question(&served), expected, "after entry {n}");
    }
}

#[test]
fn a_state_asked_since_its_version_waits_for_the_next_event() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let version = get(&served, "/v1/phone/state").json()["version"]
        .as_str()
        .unwrap()
        .to_string();
    let log = served.log.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        append(
            log.as_ref(),
            "alpha",
            "authority:sync-11",
            json!({"kind": "paused.cleared"}),
        );
    });
    let asked = Instant::now();
    let path = format!("/v1/phone/state?since={}", percent_encode(&version));
    let reply = get(&served, &path).json();
    writer.join().unwrap();
    assert!(asked.elapsed() >= Duration::from_millis(300), "{reply}");
    assert_ne!(reply["version"], json!(version));
    assert_eq!(reply["herds"][0]["paused"], Value::Null);
}

#[test]
fn a_token_revoked_while_its_state_is_held_gets_no_data() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let version = get(&served, "/v1/phone/state").json()["version"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/v1/phone/state?since={}", percent_encode(&version));
    let reply = std::thread::scope(|scope| {
        let held = scope.spawn(|| get(&served, &path));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!held.is_finished(), "the poll wasn't held");
        let trust = Trust::at(served.dir.path().join("authority"));
        assert!(trust.revoke("phone").unwrap());
        let resumed = json!({"kind": "paused.cleared"});
        append(served.log.as_ref(), "alpha", "authority:sync-11", resumed);
        held.join().unwrap()
    });
    assert_eq!(reply.status, 401, "{}", reply.body);
    assert_eq!(reply.json()["code"], json!("unauthorized"));
    assert!(!reply.body.contains("lh-1"), "{}", reply.body);
}

fn paired(served: &Served, device: &str, extra: Value) -> Reply {
    let trust = Trust::at(served.dir.path().join("authority"));
    let code = trust.issue(SystemTime::now(), None).unwrap().code;
    let mut body = json!({"code": code, "device": device});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    http(served, "POST", "/v1/pair", None, &body.to_string())
}

#[test]
fn a_token_paired_as_a_phone_opens_only_the_phone_endpoints() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let token = |reply: Reply| reply.json()["token"].as_str().unwrap().to_string();
    let phone = token(paired(&served, "pocket", json!({"phone": true})));
    let laptop = token(paired(&served, "laptop", json!({})));
    let status = |path: &str, token: &str| http(&served, "GET", path, Some(token), "").status;

    assert_eq!(status("/v1/phone/state", &phone), 200);
    for path in ["/v1/herds", "/v1/herds/alpha/log", "/v1/nowhere"] {
        let reply = http(&served, "GET", path, Some(&phone), "");
        assert_eq!(reply.status, 403, "{path}: {}", reply.body);
        assert_eq!(reply.json()["code"], json!("forbidden"), "{path}");
    }
    assert_eq!(status("/v1/herds", &laptop), 200);
    assert_eq!(status("/v1/herds/alpha/log", &laptop), 426);
}

#[test]
fn a_pairing_whose_phone_flag_is_not_a_boolean_is_refused() {
    let served = served();
    let reply = paired(&served, "pocket", json!({"phone": "yes"}));
    assert_eq!(
        (reply.status, reply.json()["code"].clone()),
        (400, json!("bad_message"))
    );
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b.is_ascii_alphanumeric() {
            true => (b as char).to_string(),
            false => format!("%{b:02X}"),
        })
        .collect()
}

#[test]
fn each_verb_the_page_sends_becomes_a_request_stamped_with_the_phones_actor() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let sent = [
        json!({"verb": "tell", "member": "lh-1", "text": "rebase"}),
        json!({"verb": "feed", "dry_run": false, "ready_timeout": 60}),
        json!({"verb": "pause", "reason": "lunch"}),
        json!({"verb": "resume"}),
    ];
    let devices =
        std::fs::read_to_string(served.dir.path().join("authority/devices.json")).unwrap();
    let person = serde_json::from_str::<Value>(&devices).unwrap()["devices"][0]["person"].clone();
    for (n, request) in sent.iter().enumerate() {
        let reply = post_request(&served, "alpha", &format!("phone-{n}"), request.clone());
        assert_eq!(reply.status, 200, "{}", reply.body);
        let seq = reply.json()["seq"].as_u64().unwrap();
        let event = served.log.read_after("alpha", seq - 1).unwrap().remove(0);
        let mut expected = request.clone();
        expected["kind"] = json!("request");
        expected["actor"] = json!({"person": person, "device": "phone", "role": "owner"});
        assert_eq!(event.body, expected);
        assert_eq!(event.write_id, format!("phone-{n}"));
    }
}

#[test]
fn a_request_sent_twice_under_one_write_id_is_appended_once() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let resume = json!({"verb": "resume"});
    let first = post_request(&served, "alpha", "phone-1", resume.clone()).json();
    let again = post_request(&served, "alpha", "phone-1", resume).json();
    let seq = first["seq"].as_u64().unwrap();
    assert_eq!(
        (
            first["duplicate"].clone(),
            again["seq"].clone(),
            again["duplicate"].clone()
        ),
        (json!(false), json!(seq), json!(true))
    );
    let requests = served.log.read_after("alpha", 0).unwrap();
    let requests: Vec<u64> = requests
        .iter()
        .filter(|e| e.body["kind"] == "request")
        .map(|e| e.seq)
        .collect();
    assert_eq!(requests, [seq]);
}

#[test]
fn a_verb_or_write_id_the_page_may_not_send_is_refused_and_appends_nothing() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    for (write_id, request, code) in [
        (
            "phone-1",
            json!({"verb": "member_set", "member": "lh-1"}),
            "bad_message",
        ),
        ("phone-2", json!({"verb": "mark_read"}), "bad_message"),
        ("phone-3", json!("resume"), "bad_message"),
        (
            "phone-5",
            json!({"verb": "resume", "host": "laptop"}),
            "bad_message",
        ),
        (
            "authority:done-1",
            json!({"verb": "resume"}),
            "bad_write_id",
        ),
    ] {
        let reply = post_request(&served, "alpha", write_id, request);
        assert_eq!(
            (reply.status, reply.json()["code"].clone()),
            (400, json!(code)),
            "{write_id}"
        );
    }
    let reply = post_request(&served, "beta", "phone-4", json!({"verb": "resume"}));
    assert_eq!(
        (reply.status, reply.json()["code"].clone()),
        (404, json!("unknown_herd"))
    );
    assert_eq!(
        super::super::tests::written(served.log.as_ref(), "alpha"),
        10
    );
    assert_eq!(served.log.herds().unwrap(), ["alpha"]);
}

#[test]
fn a_requests_answer_comes_back_once_the_authority_writes_it() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let seq = post_request(&served, "alpha", "phone-1", json!({"verb": "resume"})).json()["seq"]
        .as_u64()
        .unwrap();
    let path = format!("/v1/phone/herds/alpha/requests/{seq}");
    let forged = json!({"kind": "request.done", "request": seq, "verb": "resume", "code": 0, "message": "forged"});
    append(served.log.as_ref(), "alpha", "phone-forged", forged);
    let log = served.log.clone();
    let host = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let done = json!({"kind": "request.done", "request": seq, "verb": "resume", "code": 0, "message": "resumed alpha"});
        append(
            log.as_ref(),
            "alpha",
            &format!("authority:done-{seq}"),
            done,
        );
    });
    let reply = get(&served, &path);
    host.join().unwrap();
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        reply.json(),
        json!({"done": {"code": 0, "message": "resumed alpha"}})
    );
}

#[test]
fn a_requests_answer_is_shown_from_any_host_since_it_was_sent() {
    let defined = || json!({"kind": "herd.defined", "definition": "", "prompts": {}});
    for (answered_by, answered_first) in [("desktop", true), ("laptop", false), ("laptop", true)] {
        let served = served();
        let log = served.log.as_ref();
        append(log, "alpha", "desktop-adopt-1", defined());
        let request = json!({"kind": "request", "verb": "resume"});
        let seq = append(log, "alpha", "phone-1", request);
        let done = json!({
            "kind": "request.done", "request": seq, "verb": "resume", "code": 0,
            "message": "resumed alpha", "actor": {"device": answered_by},
        });
        let mut events = vec![
            (format!("{answered_by}-done-{seq}"), done),
            ("laptop-sync-2".to_string(), defined()),
        ];
        if !answered_first {
            events.reverse();
        }
        for (write_id, body) in events {
            append(log, "alpha", &write_id, body);
        }
        let path = format!("/v1/phone/herds/alpha/requests/{seq}");
        let answer = get(&served, &path).json();
        assert_eq!(
            answer["done"]["message"], "resumed alpha",
            "{answered_by}, {answered_first}"
        );
    }
}

#[test]
fn an_unpaired_or_revoked_browser_gets_no_data_and_no_verbs() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let resume = json!({"write_id": "phone-1", "request": {"verb": "resume"}}).to_string();
    let attempts = |token: Option<&str>| {
        [
            http(&served, "GET", "/v1/phone/state", token, ""),
            http(
                &served,
                "POST",
                "/v1/phone/herds/alpha/requests",
                token,
                &resume,
            ),
            http(
                &served,
                "GET",
                "/v1/phone/herds/alpha/requests/1",
                token,
                "",
            ),
        ]
    };
    let done =
        json!({"kind": "request.done", "request": 1, "verb": "resume", "code": 0, "message": "ok"});
    append(served.log.as_ref(), "alpha", "authority:done-1", done);
    let paired_before: Vec<u16> = attempts(Some(TOKEN)).iter().map(|r| r.status).collect();
    assert_eq!(paired_before, [200, 200, 200]);
    assert!(
        Trust::at(served.dir.path().join("authority"))
            .revoke("phone")
            .unwrap()
    );
    for token in [None, Some("not-a-paired-token"), Some(TOKEN)] {
        for reply in attempts(token) {
            assert_eq!(reply.status, 401, "{token:?}: {}", reply.body);
            assert_eq!(reply.json()["code"], json!("unauthorized"));
            assert!(!reply.body.contains("lh-1"), "{}", reply.body);
        }
    }
    let oversized = "x".repeat(5000);
    let reply = http(
        &served,
        "POST",
        "/v1/phone/herds/alpha/requests",
        None,
        &oversized,
    );
    assert_eq!(reply.status, 401, "{}", reply.body);
    assert_eq!(
        super::super::tests::written(served.log.as_ref(), "alpha"),
        12
    );
}

#[test]
fn the_pairing_link_names_where_serve_listens_with_the_code_kept_out_of_the_request() {
    let lan: IpAddr = "192.168.1.20".parse().unwrap();
    let at = |addrs: &[&str]| {
        let addrs: Vec<SocketAddr> = addrs.iter().map(|a| a.parse().unwrap()).collect();
        phone_url(&addrs, || Some(lan))
    };
    assert_eq!(
        at(&["10.0.0.5:7443"]).as_deref(),
        Some("https://10.0.0.5:7443")
    );
    assert_eq!(
        at(&["0.0.0.0:7443"]).as_deref(),
        Some("https://192.168.1.20:7443")
    );
    assert_eq!(at(&["[::1]:7443"]), None);
    assert_eq!(at(&["127.0.0.1:7443", "[::1]:7443"]), None);
    assert_eq!(
        at(&["127.0.0.1:7443", "10.0.0.5:7443"]).as_deref(),
        Some("https://10.0.0.5:7443")
    );
    assert_eq!(at(&[]), None);
    let none: Vec<SocketAddr> = vec!["0.0.0.0:7443".parse().unwrap()];
    assert_eq!(phone_url(&none, || None), None);
}

#[test]
fn the_pairing_qr_is_square() {
    let qr = super::qr("https://192.168.1.20:7443/phone#code=7K2M-QX9D-4RTW-H0BZ").unwrap();
    let lines: Vec<&str> = qr.lines().collect();
    let width = lines[0].chars().count();
    assert!(width > 20, "{qr}");
    assert!(lines.iter().all(|l| l.chars().count() == width), "{qr}");
    assert_eq!(lines.len(), width.div_ceil(2), "{qr}");
}

#[test]
fn each_herd_and_its_timeline_collapse_remembered_in_the_browsers_storage() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "const OPEN = \"loopherd-open\";",
        "const OPEN_BY_DEFAULT = { herd: true, timeline: false, messages: true };",
        "save(OPEN, herds);",
        "collapsible(herd.name, \"herd\", heading",
        "collapsible(herd.name, \"timeline\", el(\"summary\"",
        "\"question waiting\"",
        "members.length === 1 ? \"member\" : \"members\"",
        "details.tell[open] textarea",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
    let style = http(&served, "GET", "/phone.css", None, "").body;
    assert!(style.contains("summary h2"), "phone.css lacks summary h2");
}

#[test]
fn a_scanned_code_is_offered_for_pairing_only_after_the_stored_token_is_checked() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "const check = await checkPairing();",
        "if (check !== \"paired\") return pairing(code, check === \"unchecked\");",
        "await api(\"GET\", \"/v1/phone/state\", undefined, stalled.signal);",
        "This phone is already paired as ",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn a_pairing_check_that_cannot_run_is_told_apart_from_a_refused_token_and_offers_a_retry() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "return error instanceof Unauthorized ? \"unpaired\" : \"unchecked\";",
        "const PAIRING_CHECK_MS = 10 * 1000;",
        "setTimeout(() => stalled.abort(), PAIRING_CHECK_MS)",
        "couldn't be checked",
        "textContent: \"Check again\", onclick: start",
        "unchecked ? uncheckedPairing() : null",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn a_collapse_is_saved_on_the_tap_itself_and_a_failed_save_is_ignored() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "summary.onclick = () => saveOpen(herd, part, !summary.parentElement.open);",
        "try {\n    localStorage.setItem(name, JSON.stringify(value));\n  } catch {",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn a_section_opened_without_a_tap_is_saved_unless_a_render_built_or_replaced_it() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "open: isOpen(herd, part) }",
        "if (node.isConnected && node.open !== isOpen(herd, part)) saveOpen(herd, part, node.open);",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn the_page_pairs_as_a_phone_and_drops_a_draft_only_once_its_send_is_taken() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "device: device.value.trim(), phone: true }",
        "if (!sent || drafts[key] !== draft) return;\n  reviseDraft(key, () => delete drafts[key]);",
        "draft.write_id ||= newWriteId();",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn a_render_keeps_the_form_being_typed_in_or_waits_for_the_focus_to_leave() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "if (typing && !questions.has(typing.dataset.key)) {\n    deferred = herds;\n    return;",
        "replaceAround(typing.form, twin.form, main, fresh);",
        "main.addEventListener(\"focusout\"",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn a_render_drops_gone_members_drafts_and_a_write_id_sent_for_another_question() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "shownQuestions = questions;\n  settleDrafts(herds);\n  const fresh =",
        "if (owner && !herd) continue;",
        "if (owner && !herd.members.some(({ name }) => name === owner.member)) reviseDraft(key, () => delete drafts[key]);",
        "answersAnotherQuestion(key, draft)) reviseDraft(key, () => delete draft.write_id);",
        "draft.question_id = shownQuestions.get(key);",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn the_same_question_asked_again_has_an_id_of_its_own() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let member =
        |served: &Served| get(served, "/v1/phone/state").json()["herds"][0]["members"][0].clone();
    let first = member(&served);
    let entries = [
        json!({"at": "2026-12-18T10:07:00Z", "kind": "answered"}),
        json!({"at": "2026-12-18T10:08:00Z", "kind": "question", "text": "merge or rebase?"}),
    ];
    for (n, entry) in entries.into_iter().enumerate() {
        let body =
            json!({"kind": "mailbox.appended", "member": "lh-1", "index": 3 + n, "entry": entry});
        let write_id = format!("authority:sync-{n}");
        append(served.log.as_ref(), "alpha", &write_id, body);
    }
    let again = member(&served);
    assert_eq!(again["question"], first["question"]);
    assert_ne!(again["question_id"], first["question_id"]);
}

/// Runs `test`, a script beside `phone.js`, against the page's script. Only CI must have Node.js, which its runners come with.
fn run_under_node(test: &str) {
    let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/serve/phone");
    let run = std::process::Command::new("node")
        .arg("--test")
        .arg(page.join(test))
        .env("PHONE_JS", page.join("phone.js"))
        .output();
    let out = match run {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::env::var_os("CI").is_none() => {
            // `eprintln!` would be captured, and a passing test's captured output is never shown.
            writeln!(std::io::stderr(), "skipped {test}: node isn't on PATH").unwrap();
            return;
        }
        run => run.expect("node runs"),
    };
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn without_node_the_page_tests_say_they_were_skipped() {
    let no_node = TempDir::new().unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serve::phone::tests::drafts_and_write_ids_outlive_questions_reloads_and_a_second_tab",
        ])
        .env("PATH", no_node.path())
        .env_remove("CI")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("skipped drafts_test.js: node isn't on PATH"),
        "{out:?}"
    );
}

#[test]
fn drafts_and_write_ids_outlive_questions_reloads_and_a_second_tab() {
    run_under_node("drafts_test.js");
}

#[test]
fn a_request_to_a_herd_whose_publishing_laptop_is_away_is_refused_naming_it() {
    let served = served();
    let defined = json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
    append(served.log.as_ref(), "alpha", "laptop-adopt-1", defined);

    let reply = post_request(&served, "alpha", "phone-1", json!({"verb": "feed"}));

    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(reply.json()["code"], "host_not_connected");
    assert_eq!(reply.json()["message"], "host laptop is not connected");
    let events = served.log.read_after("alpha", 0).unwrap();
    assert!(events.iter().all(|e| e.body["kind"] != "request"));
}

fn phone_of(served: &Served, person: Option<&str>, device: &str, phone: bool) -> String {
    let trust = Trust::at(served.dir.path().join("authority"));
    let code = trust.issue(SystemTime::now(), person).unwrap().code;
    let paired = trust.redeem(&code, device, phone, SystemTime::now());
    paired.unwrap().unwrap()
}

fn message_as(served: &Served, token: &str, write_id: &str, request: Value) -> Reply {
    let body = json!({"write_id": write_id, "request": request}).to_string();
    let path = "/v1/phone/herds/alpha/requests";
    http(served, "POST", path, Some(token), &body)
}

#[test]
fn only_an_owners_phone_messages_the_shepherd_and_every_other_sender_is_forbidden_appending_nothing()
 {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let owner = phone_of(&served, None, "pocket", true);
    let operator = phone_of(&served, Some("alice"), "alices", true);
    let laptop = phone_of(&served, None, "laptop", false);
    let tell = json!({"verb": "shepherd_tell", "text": "what needs me?"});
    let withdraw = json!({"verb": "shepherd_withdraw", "seq": 11});
    let written = || super::super::tests::written(served.log.as_ref(), "alpha");

    for (token, why) in [
        (operator.as_str(), "only an owner"),
        (laptop.as_str(), "pair it again"),
        (TOKEN, "pair it again"),
    ] {
        for request in [&tell, &withdraw] {
            let reply = message_as(&served, token, "refused-1", request.clone());
            assert_eq!(reply.status, 403, "{}", reply.body);
            assert_eq!(reply.json()["code"], json!("forbidden"));
            assert!(reply.body.contains(why), "{}", reply.body);
        }
    }
    let socket = RemoteLog::new(
        served.running.addrs()[0].into(),
        Certificate::Pinned(served.running.fingerprint()),
        laptop,
    )
    .unwrap();
    let mut asked = tell.clone();
    asked["kind"] = json!("request");
    for body in [
        asked,
        json!({"kind": "request", "verb": "shepherd_withdraw", "seq": 11}),
        json!({"kind": "shepherd.message", "from": "olive", "at": "2026-12-21T10:00:00Z", "text": "forged"}),
        json!({"kind": "shepherd.claimed", "message": 11, "host": "laptop"}),
        json!({"kind": "shepherd.working", "message": 11, "at": "2026-12-21T10:00:00Z"}),
        json!({"kind": "shepherd.seen", "reply": 11, "person": "p-1", "name": "olive", "at": "2026-12-21T10:00:00Z"}),
    ] {
        let refused = socket.append("alpha", "laptop-1", body);
        assert!(
            matches!(&refused, Err(crate::herd_log::LogError::Transport(m)) if m.starts_with("forbidden")),
            "{refused:?}"
        );
    }
    assert_eq!(written(), 10);

    assert_eq!(message_as(&served, &owner, "pocket-1", tell).status, 200);
    assert_eq!(
        message_as(&served, &owner, "pocket-2", withdraw).status,
        200
    );
    assert_eq!(written(), 12);
}

#[test]
fn a_phones_request_never_goes_under_an_id_that_names_a_publisher() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let written = || super::super::tests::written(served.log.as_ref(), "alpha");
    let before = written();
    let owner = phone_of(&served, None, "pocket", true);
    let operator = phone_of(&served, Some("alice"), "tablet", true);
    for token in [&owner, &operator] {
        for id in [
            "evil-sync-1",
            "evil-adopt-1",
            "pocket-sync-1",
            "tablet-adopt-1",
            "sync-1",
            "xsync-1",
            "-sync-1",
        ] {
            let reply = message_as(&served, token, id, json!({"verb": "pause"}));
            assert_eq!(reply.status, 403, "{id}: {}", reply.body);
            assert_eq!(reply.json()["code"], json!("forbidden"));
        }
    }
    assert_eq!(written(), before);

    let sent = message_as(
        &served,
        &operator,
        "tablet-0a1b2c3d-1",
        json!({"verb": "pause"}),
    );
    assert_eq!(sent.status, 200, "{}", sent.body);
}

#[test]
fn a_phone_revoked_while_its_request_arrives_writes_nothing() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let written = || super::super::tests::written(served.log.as_ref(), "alpha");
    let before = written();
    for (device, request) in [
        (
            "pocket",
            json!({"verb": "shepherd_tell", "text": "feed it"}),
        ),
        ("tablet", json!({"verb": "pause"})),
    ] {
        let token = phone_of(&served, None, device, true);
        let body = json!({"write_id": device, "request": request}).to_string();
        let path = "/v1/phone/herds/alpha/requests";
        let head = request_head("POST", path, Some(&token), &body);
        let reply = exchange(&served, |stream| {
            stream.write_all(head.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let trust = Trust::at(served.dir.path().join("authority"));
            assert!(trust.revoke(device).unwrap());
            stream.write_all(body.as_bytes()).unwrap();
        });
        assert_eq!(reply.status, 401, "{}", reply.body);
    }
    assert_eq!(written(), before);
}

#[test]
fn a_message_over_4000_characters_or_naming_no_seq_is_a_bad_message() {
    let served = served();
    herd_with_a_questioning_member(served.log.as_ref());
    let owner = phone_of(&served, None, "pocket", true);
    for request in [
        json!({"verb": "shepherd_tell", "text": "é".repeat(4001)}),
        json!({"verb": "shepherd_tell", "text": "  "}),
        json!({"verb": "shepherd_tell", "text": "hi", "about": 7}),
        json!({"verb": "shepherd_tell"}),
        json!({"verb": "shepherd_withdraw"}),
    ] {
        let reply = message_as(&served, &owner, "pocket-1", request);
        assert_eq!(reply.status, 400, "{}", reply.body);
        assert_eq!(reply.json()["code"], json!("bad_message"));
    }
    let longest = json!({"verb": "shepherd_tell", "text": "é".repeat(4000), "about": "alpha"});
    assert_eq!(message_as(&served, &owner, "pocket-2", longest).status, 200);
}

#[test]
fn an_owners_state_names_each_herds_shepherd_and_its_messages_and_an_operators_leaves_both_out() {
    let served = served();
    let definition =
        |shepherd: &str| json!({"kind": "herd.defined", "definition": shepherd, "prompts": {}});
    let log = served.log.as_ref();
    append(
        log,
        "alpha",
        "authority:adopt-1",
        definition("shepherd = \"caelum\"\n"),
    );
    append(
        log,
        "beta",
        "authority:adopt-1",
        definition("repo = \"/r\"\n"),
    );
    append(
        log,
        "gone",
        "authority:adopt-1",
        json!({"kind": "herd.removed"}),
    );
    let sent = json!({"kind": "shepherd.message", "from": "olive", "at": "2026-12-21T10:00:00Z", "about": "alpha", "text": "feed it"});
    append(log, "alpha", "authority:shepherd-message-1", sent.clone());
    append(log, "alpha", "laptop-forged", sent);
    let claimed = json!({"kind": "shepherd.claimed", "message": 2, "host": "desk", "at": "2026-12-21T10:01:00Z"});
    append(log, "alpha", "authority:shepherd-claimed-3", claimed);
    let replied = json!({"kind": "shepherd.replied", "message": 2, "from": "shepherd-caelum", "host": "desk", "at": "2026-12-21T10:02:00Z", "text": "fed"});
    let reply = append(
        log,
        "alpha",
        "authority:shepherd-replied-4",
        replied.clone(),
    );
    append(log, "alpha", "laptop-forged-reply", replied);

    let owner = phone_of(&served, None, "pocket", true);
    let operator = phone_of(&served, Some("alice"), "alices", true);
    let herds = |token: &str| {
        let reply = http(&served, "GET", "/v1/phone/state", Some(token), "");
        reply.json()["herds"].as_array().unwrap().clone()
    };

    let seen = herds(&owner);
    let shepherds: Vec<&Value> = seen.iter().map(|h| &h["shepherd"]).collect();
    assert_eq!(
        shepherds,
        [&json!("shepherd-caelum"), &json!("shepherd"), &Value::Null]
    );
    assert_eq!(
        seen[0]["shepherd_messages"],
        json!([{
            "seq": 2, "from": "olive", "at": "2026-12-21T10:00:00Z", "about": "alpha",
            "text": "feed it", "state": "replied", "host": "desk",
        }])
    );
    assert_eq!(
        seen[0]["shepherd_replies"],
        json!([{
            "seq": reply, "message": 2, "from": "shepherd-caelum", "host": "desk",
            "at": "2026-12-21T10:02:00Z", "text": "fed",
        }])
    );
    for herd in herds(&operator) {
        assert!(herd.get("shepherd").is_none(), "{herd}");
        assert!(herd.get("shepherd_messages").is_none(), "{herd}");
        assert!(herd.get("shepherd_replies").is_none(), "{herd}");
    }
}

#[test]
fn a_phone_is_sent_a_herds_newest_50_messages_and_replies_and_any_older_one_waiting() {
    let served = served();
    let log = &*served.log;
    let define =
        |definition: &str| json!({"kind": "herd.defined", "definition": definition, "prompts": {}});
    append(log, "alpha", "authority:adopt-1", define(""));
    let send = |id: &str| {
        let sent = json!({"kind": "shepherd.message", "from": "olive", "at": "2026-12-29T10:00:00Z", "about": null, "text": "hi"});
        append(
            log,
            "alpha",
            &format!("authority:shepherd-message-{id}"),
            sent,
        )
    };
    let waiting = send("waiting");
    let mut sent = vec![];
    let mut replied = vec![];
    for n in 0..60 {
        let message = send(&n.to_string());
        let claimed = json!({"kind": "shepherd.claimed", "message": message, "host": "desk", "at": "2026-12-29T10:01:00Z"});
        append(
            log,
            "alpha",
            &format!("authority:shepherd-claimed-{n}"),
            claimed,
        );
        let reply = json!({"kind": "shepherd.replied", "message": message, "from": "shepherd", "host": "desk", "at": "2026-12-29T10:02:00Z", "text": "ok"});
        replied.push(append(
            log,
            "alpha",
            &format!("authority:shepherd-replied-{n}"),
            reply,
        ));
        sent.push(message);
    }
    let owner = phone_of(&served, None, "pocket", true);

    let state = http(&served, "GET", "/v1/phone/state", Some(&owner), "").json();

    let seqs = |key: &str| -> Vec<u64> {
        let listed = state["herds"][0][key].as_array().unwrap();
        listed.iter().map(|m| m["seq"].as_u64().unwrap()).collect()
    };
    assert_eq!(
        seqs("shepherd_messages"),
        [&[waiting], &sent[10..]].concat()
    );
    assert_eq!(seqs("shepherd_replies"), &replied[10..]);
}

#[test]
fn an_owners_state_names_each_herds_keeper_and_whether_it_is_the_reader() {
    let served = served();
    let owner = phone_of(&served, None, "pocket", true);
    let operator = phone_of(&served, Some("bob"), "bobs", true);
    for (herd, definition) in [
        ("api", "keeper = \"Bob\"\n"),
        ("lost", "keeper = \"nobody\"\n"),
        ("web", ""),
    ] {
        let defined = json!({"kind": "herd.defined", "definition": definition, "prompts": {}});
        append(served.log.as_ref(), herd, "authority:adopt-1", defined);
    }
    let herds = |token: &str| {
        let reply = http(&served, "GET", "/v1/phone/state", Some(token), "");
        reply.json()["herds"].as_array().unwrap().clone()
    };
    let trust = Trust::at(served.dir.path().join("authority"));
    let people = trust.people().unwrap();
    let keeper = |at: usize, mine: bool| {
        let person = &people[at].person;
        json!({"id": person.id, "name": person.name, "mine": mine})
    };

    let seen = herds(&owner);
    let keepers: Vec<&Value> = seen.iter().map(|h| &h["keeper"]).collect();
    assert_eq!(
        keepers,
        [&keeper(1, false), &keeper(0, true), &keeper(0, true)]
    );
    assert!(herds(&operator).iter().all(|h| h.get("keeper").is_none()));
}

#[test]
fn the_page_has_a_section_per_shepherd_that_sends_withdraws_and_ages_messages() {
    let served = served();
    let script = http(&served, "GET", "/phone.js", None, "").body;
    for wiring in [
        "shepherdsOf(herds).map(shepherdView), herds.length ? herds.map(herdView)",
        "if (!herd.shepherd) continue;",
        "return send(about || names[0], request,",
        "{ verb: \"shepherd_withdraw\", seq: message.seq }",
        "const UNREAD_AFTER_MS = 5 * 60 * 1000;",
        "no shepherd has picked this up",
        "`read on ${message.host}`",
        "...shepherdDraftKeys(herds).map((key) => [key, null])",
        "closest(\"main textarea, main select\")?.form.querySelector(\"textarea\")",
        "setInterval(() => main.querySelectorAll(\".waiting\").forEach(showAge)",
    ] {
        assert!(script.contains(wiring), "phone.js lacks {wiring}");
    }
}

#[test]
fn a_shepherds_thread_and_drafts_hold_across_polls_and_a_stalled_pairing_check_gives_up() {
    run_under_node("page_test.js");
}
