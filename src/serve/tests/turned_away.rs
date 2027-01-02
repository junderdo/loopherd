//! A client turned away by its authority: `account_suspended` and `service_paused` (D502).

use tungstenite::protocol::CloseFrame;

use super::*;

/// How a [`Switched`] authority refuses while it is told to.
#[derive(Clone, Copy, PartialEq)]
enum When {
    /// Every request and upgrade, and each open socket at once.
    Always,
    /// Each open socket at its next message; upgrades go through.
    OnMessage,
}

#[derive(Clone)]
struct Refusing {
    code: &'static str,
    when: When,
    /// Whether a frame says why before the close.
    frame: bool,
}

fn suspended() -> Refusing {
    Refusing {
        code: "account_suspended",
        when: When::Always,
        frame: true,
    }
}

fn paused() -> Refusing {
    Refusing {
        code: "service_paused",
        ..suspended()
    }
}

fn both() -> [Refusing; 2] {
    [suspended(), paused()]
}

const PAUSE_MS: u64 = 1_500;
const SUSPENSION: Duration = Duration::from_millis(1_500);
const REASON: &str = "ask support";

impl Refusing {
    fn body(&self) -> Value {
        let mut body = json!({"type": "error", "code": self.code, "message": REASON});
        if self.code == "service_paused" {
            body["retry_after_ms"] = json!(PAUSE_MS);
        }
        body
    }

    fn http(&self) -> &'static str {
        match self.code {
            "account_suspended" => "403 Forbidden",
            _ => "503 Service Unavailable",
        }
    }

    fn close(&self) -> u16 {
        match self.code {
            "account_suspended" => 4403,
            _ => 4503,
        }
    }

    fn error(&self) -> LogError {
        self.error_saying(REASON)
    }

    fn error_saying(&self, message: &str) -> LogError {
        let message = message.to_string();
        match self.code {
            "account_suspended" => LogError::AccountSuspended { message },
            _ => LogError::ServicePaused {
                message,
                retry_after_ms: PAUSE_MS,
            },
        }
    }

    /// What a client's command says of it.
    fn says(&self) -> &'static str {
        match self.code {
            "account_suspended" => "account suspended",
            _ => "service paused",
        }
    }
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// A fake cloud authority on an in-process log, which can be told to turn its clients away.
struct Switched {
    log: InProcessLog,
    refusing: Mutex<Option<Refusing>>,
    connections: AtomicUsize,
    stop: AtomicBool,
    /// Every write ID it was sent, refused ones too.
    writes: Mutex<Vec<String>>,
}

struct Cloud {
    serving: Arc<Switched>,
    address: std::net::SocketAddr,
    fingerprint: [u8; 32],
    _dir: TempDir,
}

impl Drop for Cloud {
    fn drop(&mut self) {
        self.serving.stop.store(true, Ordering::SeqCst);
        // Wakes the listener.
        let _ = TcpStream::connect(self.address);
    }
}

impl Cloud {
    fn start() -> Cloud {
        let dir = TempDir::new().unwrap();
        let identity = Identity::load_or_create(dir.path()).unwrap();
        let config = identity.server_config().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let serving = Arc::new(Switched {
            log: InProcessLog::new(crate::herd_state::fold),
            refusing: Mutex::default(),
            connections: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            writes: Mutex::default(),
        });
        let served = serving.clone();
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                if served.stop.load(Ordering::SeqCst) {
                    return;
                }
                served.connections.fetch_add(1, Ordering::SeqCst);
                let conn = rustls::ServerConnection::new(config.clone()).unwrap();
                let tls = rustls::StreamOwned::new(conn, tcp.unwrap());
                let served = served.clone();
                std::thread::spawn(move || served.connection(tls));
            }
        });
        Cloud {
            serving,
            address,
            fingerprint: identity.fingerprint,
            _dir: dir,
        }
    }

    fn refuse(&self, refusing: impl Into<Option<Refusing>>) {
        *self.serving.refusing.lock().unwrap() = refusing.into();
    }

    fn lift(&self) {
        self.refuse(None);
    }

    fn connections(&self) -> usize {
        self.serving.connections.load(Ordering::SeqCst)
    }

    fn client(&self) -> RemoteLog {
        let pin = Certificate::Pinned(self.fingerprint);
        RemoteLog::new(self.address.into(), pin, TOKEN)
            .unwrap()
            .asking_again_after(SUSPENSION)
    }
}

impl Switched {
    fn refusing(&self, when: When) -> Option<Refusing> {
        let refusing = self.refusing.lock().unwrap().clone();
        refusing.filter(|refusing| refusing.when == when)
    }

    fn connection(&self, mut tls: Tls) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match tls.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let text = String::from_utf8(head.clone()).unwrap();
        let path = text.split(' ').nth(1).unwrap();
        if let Some(refusing) = self.refusing(When::Always) {
            return respond(tls, refusing.http(), &refusing.body());
        }
        match path.strip_prefix("/v1/herds/") {
            None => respond(tls, "200 OK", &json!({"herds": self.log.herds().unwrap()})),
            Some(log) => {
                let herd = log.strip_suffix("/log").unwrap().to_string();
                let stream = Replayed { head, tls };
                self.socket(&herd, tungstenite::accept(stream).unwrap());
            }
        }
    }

    fn socket(&self, herd: &str, mut socket: tungstenite::WebSocket<Replayed>) {
        let poll = Some(Duration::from_millis(5));
        socket.get_ref().tls.sock.set_read_timeout(poll).unwrap();
        let mut cursor = None;
        while !self.stop.load(Ordering::SeqCst) {
            if let Some(refusing) = self.refusing(When::Always) {
                return turn_away(socket, &refusing);
            }
            if let Some(after) = cursor {
                for event in self.log.read_after(herd, after).unwrap() {
                    cursor = Some(event.seq);
                    let frame = json!({"type": "event", "seq": event.seq, "write_id": event.write_id, "body": event.body});
                    if socket.send(text_message(&frame)).is_err() {
                        return;
                    }
                }
            }
            let message = match socket.read() {
                Ok(Message::Text(text)) => serde_json::from_str::<Value>(&text).unwrap(),
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(_) => return,
            };
            if let Some(id) = message["write_id"].as_str() {
                self.writes.lock().unwrap().push(id.to_string());
            }
            if let Some(refusing) = self.refusing(When::OnMessage) {
                return turn_away(socket, &refusing);
            }
            for frame in self.answers(herd, &message, &mut cursor) {
                if socket.send(text_message(&frame)).is_err() {
                    return;
                }
            }
        }
    }

    fn answers(&self, herd: &str, message: &Value, cursor: &mut Option<u64>) -> Vec<Value> {
        let refused =
            |e: LogError| json!({"type": "error", "code": e.code(), "message": e.to_string()});
        match message["type"].as_str().unwrap() {
            "write" => {
                let id = message["write_id"].as_str().unwrap();
                let (seq, duplicate) =
                    match self.log.append(herd, id, message["body"].clone()).unwrap() {
                        Appended::New(seq) => (seq, false),
                        Appended::Duplicate(seq) => (seq, true),
                    };
                vec![json!({"type": "ack", "write_id": id, "seq": seq, "duplicate": duplicate})]
            }
            "snapshot" => match self.log.snapshot(herd) {
                Ok(snapshot) => {
                    vec![
                        json!({"type": "snapshot", "cursor": snapshot.cursor, "state": snapshot.state}),
                    ]
                }
                Err(e) => vec![refused(e)],
            },
            "follow" => {
                let mut last = message["cursor"].as_u64().unwrap();
                let events = match self.log.read_after(herd, last) {
                    Ok(events) => events,
                    Err(e) => return vec![refused(e)],
                };
                let mut frames = vec![];
                for event in events {
                    last = event.seq;
                    frames.push(json!({"type": "event", "seq": event.seq, "write_id": event.write_id, "body": event.body}));
                }
                *cursor = Some(last);
                frames.push(json!({"type": "caught_up", "cursor": last}));
                frames
            }
            _ => vec![json!({"type": "pong"})],
        }
    }
}

fn respond(mut tls: Tls, status: &str, body: &Value) {
    let body = body.to_string();
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tls.write_all(reply.as_bytes());
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

/// Says why if `refusing` does, closes with its code, and reads on until the client answers.
fn turn_away(mut socket: tungstenite::WebSocket<Replayed>, refusing: &Refusing) {
    if refusing.frame {
        let _ = socket.send(text_message(&refusing.body()));
    }
    let tcp = &socket.get_ref().tls.sock;
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let _ = socket.close(Some(CloseFrame {
        code: refusing.close().into(),
        reason: "".into(),
    }));
    while socket.read().is_ok() {}
}

/// A connection whose request head was read already, and is read again first.
struct Replayed {
    head: Vec<u8>,
    tls: Tls,
}

impl Read for Replayed {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        if self.head.is_empty() {
            return self.tls.read(into);
        }
        let count = into.len().min(self.head.len());
        into[..count].copy_from_slice(&self.head[..count]);
        self.head.drain(..count);
        Ok(count)
    }
}

impl Write for Replayed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.tls.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tls.flush()
    }
}

#[test]
fn a_client_turned_away_on_connect_hears_which_answer_it_was() {
    for refusing in both() {
        let asks: [fn(&RemoteLog) -> LogError; 5] = [
            |log| log.herds().unwrap_err(),
            |log| log.append("alpha", "w-1", json!(1)).unwrap_err(),
            |log| log.snapshot("alpha").unwrap_err(),
            |log| log.read_after("alpha", 0).unwrap_err(),
            |log| log.follow("alpha", 0).next().unwrap_err(),
        ];
        for ask in asks {
            let cloud = Cloud::start();
            cloud.refuse(refusing.clone());
            assert_eq!(ask(&cloud.client()), refusing.error());
            assert_eq!(cloud.connections(), 1, "{}", refusing.code);
        }
    }
}

#[test]
fn an_open_follow_turned_away_hears_which_answer_it_was_and_goes_on_after_its_last_event() {
    for refusing in both() {
        for frame in [true, false] {
            let cloud = Cloud::start();
            let log = &cloud.serving.log;
            log.append("alpha", "w-1", json!({"kind": "x"})).unwrap();
            let mut follow = cloud.client().follow("alpha", 0);
            assert!(matches!(follow.next(), Ok(Followed::Event(e)) if e.seq == 1));
            assert_eq!(follow.next(), Ok(Followed::CaughtUp(1)));

            let refusing = Refusing {
                frame,
                ..refusing.clone()
            };
            cloud.refuse(refusing.clone());
            let heard = follow.next().unwrap_err();

            // A close code says neither why nor how long to wait.
            match (frame, refusing.code) {
                (true, _) => assert_eq!(heard, refusing.error()),
                (false, "account_suspended") => assert_eq!(heard, refusing.error_saying("")),
                (false, _) => assert_eq!(
                    heard,
                    LogError::ServicePaused {
                        message: "".into(),
                        retry_after_ms: 30_000
                    }
                ),
            }
            assert_eq!(cloud.connections(), 1);
            if frame {
                log.append("alpha", "w-2", json!({"kind": "x"})).unwrap();
                cloud.lift();
                std::thread::sleep(SUSPENSION);
                assert!(matches!(follow.next(), Ok(Followed::Event(e)) if e.seq == 2));
            }
        }
    }
}

#[test]
fn a_write_turned_away_on_its_socket_applies_nothing_and_lands_under_its_id_once_lifted() {
    for refusing in both() {
        let cloud = Cloud::start();
        let remote = cloud.client();
        cloud.refuse(Refusing {
            when: When::OnMessage,
            ..refusing.clone()
        });

        let refused = remote.append("alpha", "w-1", json!({"kind": "x"}));
        cloud.lift();
        std::thread::sleep(SUSPENSION);
        let landed = remote.append("alpha", "w-1", json!({"kind": "x"}));

        assert_eq!(refused, Err(refusing.error()));
        assert_eq!(landed, Ok(Appended::New(1)));
        assert_eq!(*cloud.serving.writes.lock().unwrap(), ["w-1", "w-1"]);
    }
}

#[test]
fn a_batch_turned_away_says_so_of_each_event_and_the_next_waits_before_it_connects() {
    for refusing in both() {
        let cloud = Cloud::start();
        let remote = cloud.client();
        cloud.refuse(Refusing {
            when: When::OnMessage,
            ..refusing.clone()
        });
        let writes = ["w-1", "w-2"].map(|id| crate::herd_log::Write {
            id: id.into(),
            body: json!({"kind": "x"}),
        });
        let mut batches = remote.batches("alpha");

        let turned_away = vec![Err(refusing.error()); 2];
        assert_eq!(batches.append(&writes), turned_away);
        let connections = cloud.connections();
        assert_eq!(batches.append(&writes), turned_away);

        assert_eq!(cloud.connections(), connections);
    }
}

#[test]
fn every_client_of_a_pairing_turned_away_waits_before_any_connects_again() {
    for refusing in both() {
        let cloud = Cloud::start();
        cloud.refuse(refusing.clone());
        let told_at = Instant::now();
        assert_eq!(cloud.client().herds(), Err(refusing.error()));
        cloud.lift();

        let mut asked = 0;
        while cloud.client().herds().is_err() {
            assert_eq!(cloud.client().snapshot("alpha"), Err(refusing.error()));
            asked += 1;
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(asked > 3, "asked {asked} times");
        assert!(told_at.elapsed() >= SUSPENSION, "{:?}", told_at.elapsed());
        assert_eq!(cloud.connections(), 2, "{}", refusing.code);
    }
}

#[test]
fn a_pairing_turned_away_holds_back_no_other_pairing() {
    let cloud = Cloud::start();
    cloud.refuse(suspended());
    cloud.client().herds().unwrap_err();
    cloud.lift();

    let pin = Certificate::Pinned(cloud.fingerprint);
    let other = RemoteLog::new(cloud.address.into(), pin, "tok-another-account").unwrap();

    assert_eq!(other.herds(), Ok(vec![]));
}

const DEFINITION: &str = "repo = \"/src/app\"\n";

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "never {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_write_queued_during_a_pause_is_sent_as_soon_as_its_client_may_ask_again() {
    use crate::host_loop::outbox::Outbox;

    let cloud = Cloud::start();
    let state = TempDir::new().unwrap();
    let outbox = state.path().join("authority/outbox");
    std::fs::create_dir_all(&outbox).unwrap();
    let write = json!({"write_id": "laptop-1", "body": {"kind": "request", "verb": "mark_set"}});
    std::fs::write(outbox.join("alpha.jsonl"), format!("{write}\n")).unwrap();
    let send = || Outbox::in_state(state.path()).send(&cloud.client(), SystemTime::now());
    cloud.refuse(paused());
    cloud.client().herds().unwrap_err();
    cloud.lift();
    std::thread::sleep(Duration::from_millis(PAUSE_MS / 2));

    let during = send();
    wait_for("let the client ask again", || {
        cloud.client().herds().is_ok()
    });
    let after = send();

    assert_eq!(during.len(), 1, "{during:?}");
    assert!(during[0].contains(paused().says()), "{during:?}");
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(ids_of(&cloud, |_| true), ["laptop-1"]);
}

/// Refuses `cloud`'s clients for long enough that each may try again once,
/// and returns how many connections they made meanwhile.
fn refused_through_one_wait(cloud: &Cloud, refusing: &Refusing, change: impl FnOnce()) -> usize {
    // Lets a connection already being made be served.
    std::thread::sleep(Duration::from_millis(100));
    cloud.refuse(refusing.clone());
    let before = cloud.connections();
    change();
    std::thread::sleep(SUSPENSION + SUSPENSION / 2);
    cloud.connections() - before
}

fn ids_of(cloud: &Cloud, kind: impl Fn(&Value) -> bool) -> Vec<String> {
    let events = cloud.serving.log.read_after("alpha", 0).unwrap();
    let events = events.into_iter().filter(|e| kind(&e.body));
    events.map(|e| e.write_id).collect()
}

/// Runs a joined machine's host against an authority that turns it away as
/// `refusing` says while its member reports, then lifts that.
fn joined_machine_outlasts(refusing: &Refusing) {
    use crate::host_loop::MembersHost;
    use crate::host_loop::requests::People;
    use crate::joined::{Dirs, JoinedAuthority, Members};
    use crate::report::{Body, Entry, Kind};

    let cloud = Cloud::start();
    let defined = json!({"kind": "herd.defined", "definition": DEFINITION, "prompts": {}});
    let log = &cloud.serving.log;
    log.append("alpha", "desktop-adopt-1", defined).unwrap();
    let home = TempDir::new().unwrap();
    let (state, config) = (home.path().join("state"), home.path().join("config"));
    std::fs::create_dir_all(&config).unwrap();
    let url = format!("https://{}", cloud.address);
    let joined = format!("authority = {url:?}\nhost = \"laptop\"\n");
    std::fs::write(config.join("config.toml"), joined).unwrap();
    let dirs = Dirs {
        state: &state,
        config: &config,
        home: home.path(),
    };
    let key = cloud.fingerprint;
    let stores = || crate::joined::hosting(dirs, &key, &url, Members::Own).unwrap();
    let member = serde_json::from_value(json!({
        "name": "pr-7", "pane_id": "w1:p1", "session_id": null, "repo": "/r", "host": "laptop",
        "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
        "created": "2026-12-19T00:00:00Z", "herd": "alpha",
    }))
    .unwrap();
    stores().ledger_mut().record(member).unwrap();
    let herdr = crate::herdr::fake::FakeHerdr::new(&[("w1", "lap")]);
    let paths = crate::herd::Paths::under(home.path());
    let laptop = MembersHost {
        log: Arc::new(cloud.client()),
        hosting: follows_as_host(&cloud.client()),
        key,
        url: &url,
        dirs,
        desk: crate::test_fakes::desk(
            EmbeddedAuthority::new(&state, Some(&config)),
            &paths,
            &herdr,
            People::Remote,
        ),
        places: Some(state.join("places")),
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        poll: Duration::from_millis(10),
    };
    let reported = |body: &Value| body["verb"] == "mailbox_append";
    let queued = || {
        let queued = std::fs::read_to_string(state.join("authority/outbox/alpha.jsonl"));
        let queued = queued.unwrap_or_default();
        let mut lines = queued
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        let line = lines.find(|line| reported(&line["body"]));
        line.map(|line| line["write_id"].as_str().unwrap().to_string())
    };
    let stopped = AtomicBool::new(false);
    let stop = &stopped;
    std::thread::scope(|scope| {
        let _stop_when_done = StopOnDrop(stop);
        scope.spawn(move || laptop.run(stop));
        wait_for("sent the member", || {
            ids_of(&cloud, |body| body["verb"] == "member_set").len() == 1
        });

        let connections = refused_through_one_wait(&cloud, refusing, || {
            let done = Entry::new(SystemTime::now(), Body::report(Kind::Done, "merged"));
            stores().mailboxes().append("pr-7", &done).unwrap();
        });
        let kept = queued().expect("the report stays queued");
        let mut joined = JoinedAuthority::new(Arc::new(cloud.client()), &state, &key);
        let status = crate::joined::status(
            &mut joined,
            crate::herd_view::Options::default(),
            crate::status::Format::Text { color: false },
        )
        .unwrap();
        assert!(ids_of(&cloud, reported).is_empty());
        cloud.lift();
        wait_for("sent the report", || !ids_of(&cloud, reported).is_empty());

        assert!(connections < 10, "{connections} connections");
        assert_eq!(ids_of(&cloud, reported), [kept]);
        assert_eq!(status.code, 1);
        assert!(status.stdout.contains("1 herd"), "{}", status.stdout);
        let says = |line: &str| line.contains(refusing.says()) && line.contains(REASON);
        let lines: Vec<&str> = status.stderr.lines().filter(|l| says(l)).collect();
        assert_eq!(lines.len(), 2, "{}", status.stderr);
        assert!(lines[1].contains("outbox"), "{lines:?}");
    });
}

#[test]
fn a_joined_machine_outlasts_a_suspension_and_sends_its_queue_under_the_same_ids() {
    joined_machine_outlasts(&suspended());
}

#[test]
fn a_joined_machine_outlasts_a_pause_and_sends_its_queue_under_the_same_ids() {
    joined_machine_outlasts(&paused());
}

/// Runs a host publishing its herds to an authority that turns it away as
/// `refusing` says while a herd is paused here, then lifts that.
fn host_outlasts(refusing: &Refusing) {
    use crate::host_loop::HostLoop;
    use crate::host_loop::requests::{People, Writer};

    let cloud = Cloud::start();
    let dir = TempDir::new().unwrap();
    let stores = EmbeddedAuthority::at(dir.path());
    stores
        .herds()
        .create("alpha", DEFINITION, &[], &|| Ok(()))
        .unwrap();
    let herdr = crate::herdr::fake::FakeHerdr::new(&[]);
    let paths = crate::herd::Paths::under(dir.path());
    let remote = cloud.client();
    let host = HostLoop {
        log: &remote,
        hosting: Some(follows_as_host(&cloud.client())),
        label: Writer::Device("desktop".into()),
        desk: crate::test_fakes::desk(stores.clone(), &paths, &herdr, People::Remote),
        watch: crate::tui::watcher::watch(crate::herdr::fake::FakeSubscriber::default()),
        places: Some(dir.path().join("places")),
        request_poll: Duration::from_millis(10),
        sharing: None,
    };
    let paused = |body: &Value| body["kind"] == "paused.set";
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let _stop_when_done = StopOnDrop(&stop);
        let stopping = stop.clone();
        scope.spawn(move || host.run(stopping));
        wait_for("published the herd", || {
            cloud.serving.log.snapshot("alpha").is_ok()
        });

        let connections = refused_through_one_wait(&cloud, refusing, || {
            let pauses = stores.paused();
            pauses
                .write("alpha", "2026-12-25T10:00:00Z", Some("lunch"))
                .unwrap();
        });
        assert!(ids_of(&cloud, paused).is_empty());
        cloud.lift();
        wait_for("published the pause", || !ids_of(&cloud, paused).is_empty());

        assert!(connections < 10, "{connections} connections");
        assert_eq!(ids_of(&cloud, paused), ["desktop-sync-2"]);
    });
}

#[test]
fn a_host_outlasts_a_suspension_and_publishes_what_changed_meanwhile() {
    host_outlasts(&suspended());
}

#[test]
fn a_host_outlasts_a_pause_and_publishes_what_changed_meanwhile() {
    host_outlasts(&paused());
}

#[test]
fn a_machine_reading_which_hosts_are_away_hears_which_answer_turned_it_away() {
    use crate::addressed::Addressed;
    use crate::away::Unreached;
    use crate::broker::Elsewhere;

    for refusing in both() {
        let cloud = Cloud::start();
        cloud.refuse(refusing.clone());
        let (log, url) = (cloud.client(), format!("https://{}", cloud.address));
        let pairing = Box::new(move || {
            Ok(super::super::Joined {
                url: url.clone(),
                device: "laptop".into(),
                key: [7; 32],
                log: log.clone(),
            })
        });
        let addressed = Addressed::new("laptop".into(), pairing, "check the authority is up");

        let error = addressed.away("alpha").map(drop).unwrap_err();

        assert!(error.is::<Unreached>(), "{error:#}");
        let said = error.to_string();
        assert!(said.ends_with(&refusing.error().to_string()), "{said}");
    }
}
