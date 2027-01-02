use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes `contents` to an executable `path` from a child process. A file this
/// process held open for writing can leak into a sibling test's fork and make
/// running `path` fail with ETXTBSY.
pub(crate) fn executable(path: &Path, contents: impl AsRef<[u8]>) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(contents.as_ref()).unwrap();
    drop(stdin);
    assert!(
        child.wait().unwrap().success(),
        "writing {}",
        path.display()
    );
}

thread_local! {
    static FAKE_ENV: std::cell::RefCell<Vec<(&'static str, std::ffi::OsString)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// An env lookup, for `Paths::env`, holding only `CLAUDE_CODE_TMPDIR` as `dir`
/// on this test's thread, so the lead's sandbox finds its temp dir there.
pub(crate) fn claude_tmpdir_env(dir: &Path) -> fn(&str) -> Option<std::ffi::OsString> {
    fake_env(&[("CLAUDE_CODE_TMPDIR", dir)])
}

/// An env lookup, for `Paths::env`, holding only `vars` on this test's thread.
pub(crate) fn fake_env(vars: &[(&'static str, &Path)]) -> fn(&str) -> Option<std::ffi::OsString> {
    FAKE_ENV.set(vars.iter().map(|(k, v)| (*k, v.into())).collect());
    |name| {
        FAKE_ENV.with_borrow(|vars| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.clone())
        })
    }
}

/// `claude-<uid>`, the dir Claude Code makes for this user in its temp base.
#[cfg(unix)]
pub(crate) fn claude_uid_dir() -> String {
    // SAFETY: getuid can't fail and touches no memory.
    format!("claude-{}", unsafe { libc::getuid() })
}

/// A remote authority, a real `serve`, that a machine's config hosts its herds on.
pub(crate) struct RemoteAuthority {
    running: Option<crate::serve::Running>,
    dir: tempfile::TempDir,
}

impl RemoteAuthority {
    /// Serves `people`, `devices.json`'s, and pairs the machine configured in
    /// `config` as the device of the one whose ID is `own`.
    pub(crate) fn hosting(config: &Path, people: serde_json::Value, own: &str) -> Self {
        let log = crate::herd_log::InProcessLog::new(crate::herd_state::fold);
        RemoteAuthority::hosting_log(config, people, own, std::sync::Arc::new(log))
    }

    /// As [`Self::hosting`], on `log`.
    pub(crate) fn hosting_log(
        config: &Path,
        people: serde_json::Value,
        own: &str,
        log: std::sync::Arc<crate::herd_log::InProcessLog>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let device = serde_json::json!({
            "name": "desk", "token_sha256": crate::serve::token_sha256("tok-desk"), "person": own,
        });
        let remote = RemoteAuthority { running: None, dir };
        remote.write(&serde_json::json!({"people": people, "devices": [device]}));
        let running = crate::serve::start(crate::serve::Config {
            listen: vec!["127.0.0.1:0".parse().unwrap()],
            dir: remote.dir.path().join("authority"),
            log,
            request_timeout: crate::serve::REQUEST_TIMEOUT,
            defines: Box::new(|_| Ok(false)),
            keeps_private: Box::new(|_| Ok(false)),
        })
        .unwrap();
        host_on(config, running.addrs()[0], running.fingerprint());
        RemoteAuthority {
            running: Some(running),
            ..remote
        }
    }

    fn write(&self, devices: &serde_json::Value) {
        let authority = self.dir.path().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("devices.json"), devices.to_string()).unwrap();
    }

    /// Gives the person whose ID is `id` another name, as a renamed GitHub login does.
    pub(crate) fn rename(&self, id: &str, name: &str) {
        let path = self.dir.path().join("authority/devices.json");
        let mut devices: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let people = devices["people"].as_array_mut().unwrap();
        people.iter_mut().find(|p| p["id"] == id).unwrap()["name"] = name.into();
        self.write(&devices);
    }

    /// Stops it answering, as an outage does.
    pub(crate) fn stop(&mut self) {
        self.running = None;
    }
}

/// Pairs the machine configured in `config` with the authority at `addr`, to host its herds on.
fn host_on(config: &Path, addr: std::net::SocketAddr, fingerprint: [u8; 32]) {
    let url = format!("https://{addr}");
    let pin = crate::serve::hex(&fingerprint);
    let client = serde_json::json!({
        "url": url, "device": "desk", "token": "tok-desk", "pin": pin,
    });
    std::fs::create_dir_all(config.join("authority")).unwrap();
    std::fs::write(config.join("authority/client.json"), client.to_string()).unwrap();
    crate::config::set_hosted_authority(&config.join("config.toml"), &url).unwrap();
}

/// A remote authority that hangs up on every read of its people, and counts them.
pub(crate) struct HangsUp(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl HangsUp {
    /// One that the machine configured in `config` hosts its herds on.
    pub(crate) fn hosting(config: &Path) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        host_on(config, listener.local_addr().unwrap(), [0; 32]);
        let reads = HangsUp(Default::default());
        let count = reads.0.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                // Before the hang-up that ends the read, so its reader sees it counted.
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });
        reads
    }

    pub(crate) fn reads(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Owners `alice`, the first, and `dana`; operator `bob`, with a linked login; `carol`, removed.
pub(crate) fn cloud_people() -> serde_json::Value {
    serde_json::json!([
        {"id": "p-alice", "name": "alice", "role": "owner"},
        {"id": "p-dana", "name": "dana", "role": "owner", "github": "dana-gh"},
        {"id": "p-bob", "name": "bob", "role": "operator", "github": "bob-gh"},
        {"id": "p-carol", "name": "carol", "role": "operator", "removed_at": "2026-12-17T20:00:00Z"},
    ])
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn writes_a_file_that_runs() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("a fake");

        executable(&fake, "#!/bin/sh\necho ran \"$@\"\n");

        let mode = std::fs::metadata(&fake).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let out = Command::new(&fake).arg("x").output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "ran x\n");
    }
}

/// An authority's log whose herds can be deleted, and that refuses a request
/// to a herd with no log (D557), folding as an authority does.
pub(crate) struct DeletingLog(std::sync::Mutex<std::sync::Arc<crate::herd_log::InProcessLog>>);

impl DeletingLog {
    pub fn new() -> Self {
        DeletingLog(std::sync::Mutex::new(Self::empty()))
    }

    fn empty() -> std::sync::Arc<crate::herd_log::InProcessLog> {
        std::sync::Arc::new(crate::herd_log::InProcessLog::new(crate::herd_state::fold))
    }

    pub fn log(&self) -> std::sync::Arc<crate::herd_log::InProcessLog> {
        self.0.lock().unwrap().clone()
    }

    /// Deletes every herd.
    pub fn delete_all(&self) {
        *self.0.lock().unwrap() = Self::empty();
    }
}

impl crate::herd_log::HerdLog for DeletingLog {
    fn append(
        &self,
        herd: &str,
        write_id: &str,
        body: serde_json::Value,
    ) -> Result<crate::herd_log::Appended, crate::herd_log::LogError> {
        let log = self.log();
        if body["kind"] == "request" {
            log.shared_snapshot(herd)?;
        }
        log.append(herd, write_id, body)
    }

    fn read_after(
        &self,
        herd: &str,
        cursor: u64,
    ) -> Result<Vec<crate::herd_log::Event>, crate::herd_log::LogError> {
        self.log().read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, crate::herd_log::LogError> {
        self.log().snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, crate::herd_log::LogError> {
        self.log().herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), crate::herd_log::LogError> {
        self.log().compact(herd, through)
    }
}

/// A fake authority's log that refuses its next appends with `refusals`, in
/// order, and appends normally after them. It records every write ID it was sent.
pub(crate) struct RefusingLog {
    pub inner: crate::herd_log::InProcessLog,
    refusals: std::sync::Mutex<std::collections::VecDeque<crate::herd_log::LogError>>,
    later: std::sync::Mutex<Option<(usize, crate::herd_log::LogError)>>,
    /// How many more appends are taken before the rest are refused for good.
    pub full_after: std::sync::Mutex<Option<usize>>,
    pub tries: std::sync::Mutex<Vec<(String, std::time::Instant)>>,
}

impl RefusingLog {
    pub fn new(refusals: impl IntoIterator<Item = crate::herd_log::LogError>) -> Self {
        RefusingLog::folding(crate::herd_log::bodies, refusals)
    }

    pub fn folding(
        fold: crate::herd_log::Fold,
        refusals: impl IntoIterator<Item = crate::herd_log::LogError>,
    ) -> Self {
        RefusingLog {
            inner: crate::herd_log::InProcessLog::new(fold),
            refusals: std::sync::Mutex::new(refusals.into_iter().collect()),
            later: std::sync::Mutex::default(),
            full_after: std::sync::Mutex::default(),
            tries: std::sync::Mutex::default(),
        }
    }

    /// Refuses with `refusal` the append after the next `takes`.
    pub fn refuse_after(&self, takes: usize, refusal: crate::herd_log::LogError) {
        *self.later.lock().unwrap() = Some((takes, refusal));
    }

    pub fn tried_ids(&self) -> Vec<String> {
        let tries = self.tries.lock().unwrap();
        tries.iter().map(|(id, _)| id.clone()).collect()
    }
}

impl crate::herd_log::HerdLog for RefusingLog {
    fn append(
        &self,
        herd: &str,
        write_id: &str,
        body: serde_json::Value,
    ) -> Result<crate::herd_log::Appended, crate::herd_log::LogError> {
        let now = std::time::Instant::now();
        self.tries.lock().unwrap().push((write_id.to_string(), now));
        let mut later = self.later.lock().unwrap();
        if let Some((takes, refusal)) = later.take() {
            match takes {
                0 => return Err(refusal),
                _ => *later = Some((takes - 1, refusal)),
            }
        }
        if let Some(takes) = &mut *self.full_after.lock().unwrap() {
            if *takes == 0 {
                return Err(crate::herd_log::LogError::QuotaExceeded {
                    write_id: write_id.into(),
                    message: "the history is full".into(),
                });
            }
            *takes -= 1;
        }
        match self.refusals.lock().unwrap().pop_front() {
            Some(refusal) => Err(refusal),
            None => self.inner.append(herd, write_id, body),
        }
    }

    fn read_after(
        &self,
        herd: &str,
        cursor: u64,
    ) -> Result<Vec<crate::herd_log::Event>, crate::herd_log::LogError> {
        self.inner.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, crate::herd_log::LogError> {
        self.inner.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, crate::herd_log::LogError> {
        self.inner.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), crate::herd_log::LogError> {
        self.inner.compact(herd, through)
    }
}

type Appending<'a> = dyn Fn(&str, &str) + Send + Sync + 'a;

/// `inner`, telling `appended` the herd and write ID of each event it takes,
/// and `asked` each herd whose log is read by name.
pub(crate) struct ToldLog<'a> {
    pub inner: &'a dyn crate::herd_log::HerdLog,
    pub appended: Box<Appending<'a>>,
    pub asked: Box<dyn Fn(&str) + Send + Sync + 'a>,
}

impl crate::herd_log::HerdLog for ToldLog<'_> {
    fn append(
        &self,
        herd: &str,
        write_id: &str,
        body: serde_json::Value,
    ) -> Result<crate::herd_log::Appended, crate::herd_log::LogError> {
        let appended = self.inner.append(herd, write_id, body)?;
        (self.appended)(herd, write_id);
        Ok(appended)
    }

    fn read_after(
        &self,
        herd: &str,
        cursor: u64,
    ) -> Result<Vec<crate::herd_log::Event>, crate::herd_log::LogError> {
        (self.asked)(herd);
        self.inner.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, crate::herd_log::LogError> {
        (self.asked)(herd);
        self.inner.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, crate::herd_log::LogError> {
        self.inner.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), crate::herd_log::LogError> {
        self.inner.compact(herd, through)
    }
}

/// A follow of a host that has answered whatever request it is asked to follow, with code 0.
pub(crate) fn answered(_herd: &str, seq: u64) -> Box<dyn crate::herd_log::Follow> {
    struct Answered(u64);
    impl crate::herd_log::Follow for Answered {
        fn next(&mut self) -> Result<crate::herd_log::Followed, crate::herd_log::LogError> {
            Ok(crate::herd_log::Followed::Event(crate::herd_log::Event {
                seq: self.0 + 1,
                write_id: "authority:done-1".into(),
                body: serde_json::json!({"kind": "request.done", "request": self.0, "code": 0, "message": "resumed"}),
            }))
        }
    }
    Box::new(Answered(seq))
}

/// A request desk on `authority` and `herdr`, with no pull requests and this process as the caller.
pub(crate) fn desk<'a>(
    authority: crate::authority::EmbeddedAuthority,
    paths: &'a crate::herd::Paths,
    herdr: &'a (dyn crate::herdr::Herdr + Sync),
    people: crate::host_loop::requests::People,
) -> crate::host_loop::requests::Desk<'a> {
    use crate::process::Procs;
    const NO_PRS: crate::github::fake::FakePrs =
        crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
    let pid = std::process::id();
    crate::host_loop::requests::Desk {
        authority,
        paths,
        herdr,
        procs: &crate::process::ProcFs,
        process: crate::ledger::Process {
            pid,
            start: crate::process::ProcFs.start(pid).unwrap(),
        },
        claude_dir: None,
        live: |session| session.to_string(),
        backgrounded: |_, _| None,
        spawn_waiter: |_, _| Ok(()),
        prs: &NO_PRS,
        lfs: &crate::lfs_lock::GitLfs,
        people,
        notify: |_, _, _| {},
    }
}

/// Follows an in-process log as the socket's follower does: one overtaken by
/// compaction restarts from the herd's snapshot.
pub(crate) fn restarting_follow(
    log: std::sync::Arc<crate::herd_log::InProcessLog>,
    herd: &str,
    cursor: u64,
) -> Box<dyn crate::herd_log::Follow> {
    use crate::herd_log::{Follow, Followed, HerdLog, InProcessLog, LogError};
    struct Restarting {
        log: std::sync::Arc<InProcessLog>,
        herd: String,
        cursor: u64,
    }
    impl Follow for Restarting {
        fn next(&mut self) -> Result<Followed, LogError> {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let events = match self.log.read_after(&self.herd, self.cursor) {
                Err(LogError::CursorCompacted { .. }) => {
                    let snapshot = self.log.snapshot(&self.herd)?;
                    self.cursor = snapshot.cursor;
                    return Ok(Followed::Restarted(snapshot));
                }
                read => read?,
            };
            match events.into_iter().next() {
                Some(event) => {
                    self.cursor = event.seq;
                    Ok(Followed::Event(event))
                }
                None => Ok(Followed::CaughtUp(self.cursor)),
            }
        }
    }
    Box::new(Restarting {
        log,
        herd: herd.to_string(),
        cursor,
    })
}

/// Follows that hear nothing, for a host loop whose log can't say who follows it.
pub(crate) fn quiet_follows() -> std::sync::Arc<crate::joined::Follows> {
    struct Quiet;
    impl crate::herd_log::Follow for Quiet {
        fn next(&mut self) -> Result<crate::herd_log::Followed, crate::herd_log::LogError> {
            std::thread::sleep(std::time::Duration::from_millis(10));
            Ok(crate::herd_log::Followed::CaughtUp(0))
        }
    }
    std::sync::Arc::new(|_: &str, _: u64| Box::new(Quiet) as Box<dyn crate::herd_log::Follow>)
}

/// The two halves of a host loop.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Half {
    Runner,
    Publisher,
}

/// A log that panics when the given half of the loop asks for its herds.
pub(crate) struct Panicking(pub Half);

impl crate::herd_log::HerdLog for Panicking {
    fn append(
        &self,
        herd: &str,
        _: &str,
        _: serde_json::Value,
    ) -> std::result::Result<crate::herd_log::Appended, crate::herd_log::LogError> {
        Err(crate::herd_log::LogError::UnknownHerd(herd.into()))
    }

    fn read_after(
        &self,
        _: &str,
        _: u64,
    ) -> Result<Vec<crate::herd_log::Event>, crate::herd_log::LogError> {
        Ok(vec![])
    }

    fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, crate::herd_log::LogError> {
        Err(crate::herd_log::LogError::UnknownHerd(herd.into()))
    }

    fn herds(&self) -> Result<Vec<String>, crate::herd_log::LogError> {
        let asking = match std::thread::current().name() {
            Some("requests") => Half::Runner,
            _ => Half::Publisher,
        };
        assert!(asking != self.0, "the log broke");
        Ok(vec![])
    }

    fn compact(&self, _: &str, _: u64) -> Result<(), crate::herd_log::LogError> {
        Ok(())
    }
}

/// A herd's log on a cloud authority far away: `PER_SECOND` writes a second
/// after the `burst` it still takes at once (D458), and [`FarLog::ROUND_TRIP`]
/// to each answer. Its time is its own, and passes only as it is waited for.
pub(crate) struct FarLog {
    pub inner: RefusingLog,
    start: std::time::Instant,
    /// How many more events land before the connection is cut, with no answer
    /// to any of the batch then on its way.
    pub cut_after: std::sync::Mutex<Option<usize>>,
    /// After how many events others write so much that it takes nothing more just then.
    pub drained_after: std::sync::Mutex<Vec<usize>>,
    /// The writes it refuses, by how many arrived before, each with why. It takes those behind them.
    pub refuses: std::sync::Mutex<std::collections::BTreeMap<usize, crate::herd_log::LogError>>,
    /// The write IDs it refused as used for another event, which stay so.
    reused: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// How long it is over each write of a batch.
    pub each_takes: std::time::Duration,
    /// How many writes arrived, and how many of them landed.
    arrived: std::sync::atomic::AtomicUsize,
    landed: std::sync::atomic::AtomicUsize,
    /// How many writes it refused as too fast.
    pub refused: std::sync::atomic::AtomicUsize,
    /// The events that landed behind one refused in their batch.
    pub overtook: std::sync::Mutex<Vec<serde_json::Value>>,
    /// The size of each batch it was sent.
    pub batches: std::sync::Mutex<Vec<usize>>,
    /// How long it has been running.
    now: std::sync::Mutex<std::time::Duration>,
    /// The writes it takes now, as of when it last looked.
    tokens: std::sync::Mutex<(f64, std::time::Duration)>,
}

impl FarLog {
    pub const PER_SECOND: f64 = 20.0;
    pub const ROUND_TRIP: std::time::Duration = std::time::Duration::from_millis(300);

    pub fn new(burst: f64) -> FarLog {
        FarLog {
            inner: RefusingLog::folding(crate::herd_state::fold, []),
            start: std::time::Instant::now(),
            cut_after: std::sync::Mutex::default(),
            drained_after: std::sync::Mutex::default(),
            refuses: std::sync::Mutex::default(),
            reused: std::sync::Mutex::default(),
            each_takes: std::time::Duration::ZERO,
            arrived: std::sync::atomic::AtomicUsize::new(0),
            landed: std::sync::atomic::AtomicUsize::new(0),
            refused: std::sync::atomic::AtomicUsize::new(0),
            overtook: std::sync::Mutex::default(),
            batches: std::sync::Mutex::default(),
            now: std::sync::Mutex::default(),
            tokens: std::sync::Mutex::new((burst, std::time::Duration::ZERO)),
        }
    }

    /// One that takes everything at once but the writes `refused`, by how many arrived before.
    pub fn refusing(
        refused: impl IntoIterator<Item = usize>,
        why: &crate::herd_log::LogError,
    ) -> FarLog {
        let refuses = refused.into_iter().map(|at| (at, why.clone())).collect();
        FarLog {
            refuses: std::sync::Mutex::new(refuses),
            ..FarLog::new(f64::INFINITY)
        }
    }

    /// Refuses as too fast the write after the next `takes`.
    pub fn refuse_later(&self, takes: usize) {
        let arrived = self.arrived.load(std::sync::atomic::Ordering::SeqCst);
        let mut refuses = self.refuses.lock().unwrap();
        refuses.insert(arrived + takes, too_fast());
    }

    pub fn elapsed(&self) -> std::time::Duration {
        *self.now.lock().unwrap()
    }

    pub fn pass_time(&self, by: std::time::Duration) {
        *self.now.lock().unwrap() += by;
    }

    /// One write as it arrives, refused when it comes too fast.
    fn take(
        &self,
        herd: &str,
        write_id: &str,
        body: serde_json::Value,
    ) -> Result<crate::herd_log::Appended, crate::herd_log::LogError> {
        let now = self.elapsed();
        let counted = std::sync::atomic::Ordering::SeqCst;
        let arrived = self.arrived.fetch_add(1, counted);
        let mut reused = self.reused.lock().unwrap();
        let mut refused = self.refuses.lock().unwrap().remove(&arrived);
        if let Some(crate::herd_log::LogError::WriteIdReused(_)) = refused {
            reused.insert(write_id.into());
        }
        if reused.contains(write_id) {
            refused = Some(crate::herd_log::LogError::WriteIdReused(write_id.into()));
        }
        drop(reused);
        if let Some(why) = refused {
            self.refused.fetch_add(1, counted);
            return Err(why);
        }
        let mut tokens = self.tokens.lock().unwrap();
        let (held, since) = *tokens;
        let most = f64::max(held, 100.0);
        let mut held = (held + (now - since).as_secs_f64() * FarLog::PER_SECOND).min(most);
        let landed = self.landed.load(counted);
        self.drained_after.lock().unwrap().retain(|after| {
            let due = *after <= landed;
            if due {
                held = 0.0;
            }
            !due
        });
        if held < 1.0 {
            self.refused.fetch_add(1, counted);
            *tokens = (held, now);
            let wait = (1.0 - held) / FarLog::PER_SECOND * 1000.0;
            return Err(crate::herd_log::LogError::RateLimited {
                write_id: write_id.into(),
                retry_after_ms: wait.ceil() as u64,
            });
        }
        *tokens = (held - 1.0, now);
        drop(tokens);
        let answer = crate::herd_log::HerdLog::append(&self.inner, herd, write_id, body);
        self.landed.fetch_add(usize::from(answer.is_ok()), counted);
        answer
    }
}

/// The refusal of a write that came too fast, which may be sent again at once.
pub(crate) fn too_fast() -> crate::herd_log::LogError {
    crate::herd_log::LogError::RateLimited {
        write_id: String::new(),
        retry_after_ms: 0,
    }
}

impl crate::host_loop::pace::Clock for FarLog {
    fn now(&self) -> std::time::Instant {
        self.start + self.elapsed()
    }

    fn sleep(&self, wait: std::time::Duration) {
        self.pass_time(wait);
    }
}

/// One connection to a [`FarLog`], and whether it is open.
struct FarSocket<'a>(&'a FarLog, &'a str, bool);

impl crate::herd_log::Batches for FarSocket<'_> {
    fn append(
        &mut self,
        writes: &[crate::herd_log::Write],
    ) -> Vec<Result<crate::herd_log::Appended, crate::herd_log::LogError>> {
        let FarSocket(far, herd, open) = self;
        if !std::mem::replace(open, true) {
            far.pass_time(FarLog::ROUND_TRIP * 3);
        }
        far.batches.lock().unwrap().push(writes.len());
        far.pass_time(FarLog::ROUND_TRIP / 2);
        let mut answers = vec![];
        for write in writes {
            let mut cut_after = far.cut_after.lock().unwrap();
            if *cut_after == Some(0) {
                *cut_after = None;
                *open = false;
                let cut = crate::herd_log::LogError::Transport("connection reset".into());
                return vec![Err(cut); writes.len()];
            }
            *cut_after = cut_after.map(|left| left - 1);
            let answer = far.take(herd, &write.id, write.body.clone());
            if answer.is_ok() && answers.iter().any(Result::is_err) {
                far.overtook.lock().unwrap().push(write.body.clone());
            }
            answers.push(answer);
            far.pass_time(far.each_takes);
        }
        far.pass_time(FarLog::ROUND_TRIP / 2);
        answers
    }
}

impl crate::herd_log::HerdLog for FarLog {
    fn batches<'a>(&'a self, herd: &'a str) -> Box<dyn crate::herd_log::Batches + 'a> {
        Box::new(FarSocket(self, herd, false))
    }

    /// Over a connection of its own, which takes three round trips to open.
    fn append(
        &self,
        herd: &str,
        write_id: &str,
        body: serde_json::Value,
    ) -> Result<crate::herd_log::Appended, crate::herd_log::LogError> {
        self.pass_time(FarLog::ROUND_TRIP * 3 + FarLog::ROUND_TRIP / 2);
        let taken = self.take(herd, write_id, body);
        self.pass_time(FarLog::ROUND_TRIP / 2);
        taken
    }

    fn read_after(
        &self,
        herd: &str,
        cursor: u64,
    ) -> Result<Vec<crate::herd_log::Event>, crate::herd_log::LogError> {
        self.pass_time(FarLog::ROUND_TRIP * 4);
        self.inner.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, crate::herd_log::LogError> {
        self.pass_time(FarLog::ROUND_TRIP * 4);
        self.inner.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, crate::herd_log::LogError> {
        self.pass_time(FarLog::ROUND_TRIP * 4);
        self.inner.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), crate::herd_log::LogError> {
        self.inner.compact(herd, through)
    }
}
