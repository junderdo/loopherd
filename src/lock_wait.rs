//! Cards and members waiting on a Git LFS lock held elsewhere (D299): a
//! card refused its locks before it starts, and a member whose
//! `loopherd lock` was refused mid-work. The herd's round polls each path
//! and resumes the wait once it frees.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::herd::Paths;
use crate::lfs_lock::{LockServer, Refusal, Taker};

/// How long after a wait starts its path is first polled.
pub const FIRST_POLL: Duration = Duration::from_secs(30);
/// The longest a poll backs off to.
pub const MAX_POLL: Duration = Duration::from_secs(10 * 60);
/// How long a wait lasts before it becomes a question for the human,
/// unless its herd file sets `lock_wait_timeout`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

const STORE_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    /// The waiting member, or the member a waiting card would start.
    pub name: String,
    /// What a running member gives `loopherd lock` again once the path frees;
    /// `None` for a card not yet started.
    pub retry: Option<String>,
    pub path: String,
    /// `<herd>/<member>` from the lock ledger, else the server's owner name.
    pub holder: String,
    /// When the holder took the lock, or when the wait started if the server didn't say.
    pub since: String,
    pub started: String,
    pub next_poll: String,
    /// Seconds between this wait's polls, doubling to [`MAX_POLL`].
    pub backoff: u64,
}

impl Wait {
    /// How long it has waited at `now`.
    pub fn waited(&self, now: SystemTime) -> Duration {
        let started = read_stamp(&self.started).unwrap_or(now);
        now.duration_since(started).unwrap_or_default()
    }

    /// `<path> is held by <holder> since <time>`.
    pub fn held(&self) -> String {
        format!(
            "{} is held by {} since {}",
            self.path,
            crate::private_names::holder(&self.holder),
            self.since
        )
    }
}

/// One herd's waits, kept on this host beside the lock ledger.
pub struct LockWaits {
    /// The state dir, which holds the lock ledger too.
    dir: PathBuf,
    file: PathBuf,
}

impl LockWaits {
    pub fn of(paths: &Paths, herd: &str) -> LockWaits {
        LockWaits::in_dir(&paths.state, herd)
    }

    pub fn in_dir(dir: &Path, herd: &str) -> LockWaits {
        LockWaits {
            dir: dir.to_path_buf(),
            file: dir.join("lock-waits").join(format!("{herd}.json")),
        }
    }

    pub fn all(&self) -> Result<Vec<Wait>> {
        self.read()
    }

    pub fn get(&self, name: &str) -> Result<Option<Wait>> {
        Ok(self.read()?.into_iter().find(|w| w.name == name))
    }

    /// Records `name` as waiting on `refusal`'s path at `now`. A wait it
    /// already has on that path keeps its start and backoff.
    pub fn wait(
        &self,
        name: &str,
        retry: Option<&str>,
        refusal: &Refusal,
        now: SystemTime,
    ) -> Result<Wait> {
        let (_, wait) = self.change(|waits| {
            let started = stamp(now);
            let told = (!refusal.since.is_empty()).then(|| refusal.since.clone());
            let kept = waits
                .iter()
                .position(|w| w.name == name && w.path == refusal.path)
                .map(|at| waits.remove(at));
            waits.retain(|w| w.name != name);
            let wait = match kept {
                Some(kept) => Wait {
                    holder: refusal.holder.clone(),
                    since: told.unwrap_or(kept.since.clone()),
                    retry: retry.map(str::to_string),
                    ..kept
                },
                None => Wait {
                    name: name.to_string(),
                    retry: retry.map(str::to_string),
                    path: refusal.path.clone(),
                    holder: refusal.holder.clone(),
                    since: told.unwrap_or(started.clone()),
                    started,
                    next_poll: stamp(now + FIRST_POLL),
                    backoff: FIRST_POLL.as_secs(),
                },
            };
            waits.push(wait.clone());
            wait
        })?;
        Ok(wait)
    }

    pub fn clear(&self, name: &str) -> Result<()> {
        self.change(|waits| waits.retain(|w| w.name != name))
            .map(drop)
    }

    /// Clears `wait` alone, so one its name started since stays.
    pub fn drop_wait(&self, wait: &Wait) -> Result<()> {
        self.change(|waits| waits.retain(|w| !same_wait(w, wait)))
            .map(drop)
    }

    /// Runs `f` on the waits under the store's lock and writes them back,
    /// returning them and what `f` did.
    fn change<R>(&self, f: impl FnOnce(&mut Vec<Wait>) -> R) -> Result<(Vec<Wait>, R)> {
        let _turn = self.turn()?;
        let mut waits = self.read()?;
        let before = waits.clone();
        let out = f(&mut waits);
        if waits != before {
            self.write(&waits)?;
        }
        Ok((waits, out))
    }

    fn turn(&self) -> Result<crate::lock::Lock> {
        let mut name = self.file.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let path = self.file.with_file_name(name);
        let dir = path.parent().context("lock waits have no folder")?;
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        crate::lock::Lock::wait(file, STORE_WAIT)
            .with_context(|| format!("lock {}", path.display()))
    }

    fn read(&self) -> Result<Vec<Wait>> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("read {}", self.file.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("read {}", self.file.display())),
        }
    }

    fn write(&self, waits: &[Wait]) -> Result<()> {
        let text = serde_json::to_string_pretty(waits)?;
        crate::install_hook::write_atomically(&self.file, text.as_bytes())
    }
}

/// Whether member `name` of `herd` is parked waiting on a lock, so it
/// never counts as stalled. An unreadable store counts as no.
pub fn parked(paths: &Paths, herd: &str, name: &str) -> bool {
    let wait = LockWaits::of(paths, herd).get(name);
    wait.is_ok_and(|w| w.is_some_and(|w| w.retry.is_some()))
}

/// Asks the server about each wait whose poll is due at `now`, backing it
/// off, and returns those whose path is free. They stay recorded until the
/// caller resumes each and clears it. The server is asked outside the
/// store's lock, so a feed recording a wait meanwhile isn't held up.
pub fn poll(waits: &LockWaits, server: &dyn LockServer, now: SystemTime) -> Result<Vec<Wait>> {
    let due: Vec<Wait> = (waits.all()?.into_iter())
        .filter(|w| read_stamp(&w.next_poll).is_none_or(|at| at <= now))
        .collect();
    let mut asked = vec![];
    for wait in due {
        let holder = crate::lfs_lock::holder(server, &waits.dir, &wait.path)
            .with_context(|| format!("who holds {}", wait.path))?;
        asked.push((wait, holder));
    }
    let (_, freed) = waits.change(|recorded| {
        let mut freed = vec![];
        for (seen, holder) in asked {
            let Some(wait) = recorded.iter_mut().find(|w| same_wait(w, &seen)) else {
                continue;
            };
            let backoff = Duration::from_secs(wait.backoff.saturating_mul(2)).min(MAX_POLL);
            wait.backoff = backoff.as_secs();
            wait.next_poll = stamp(now + backoff);
            match holder {
                None => freed.push(wait.clone()),
                Some((holder, since)) => {
                    wait.holder = holder;
                    if !since.is_empty() {
                        wait.since = since;
                    }
                }
            }
        }
        freed
    })?;
    Ok(freed)
}

fn same_wait(a: &Wait, b: &Wait) -> bool {
    a.name == b.name && a.path == b.path && a.started == b.started
}

fn read_stamp(text: &str) -> Option<SystemTime> {
    humantime::parse_rfc3339_weak(text).ok()
}

/// `loopherd lock <entry>` for `taker`, a running member: the paths it now
/// holds, any wait of its own cleared. A path held elsewhere records it as
/// waiting and fails, telling it to commit and end its turn.
pub fn lock(
    server: &dyn LockServer,
    state: &Path,
    waits: &LockWaits,
    repo: &Path,
    entry: &str,
    taker: Taker,
    now: SystemTime,
) -> Result<Vec<String>> {
    match crate::lfs_lock::lock_more(server, state, repo, entry, taker, now)? {
        Ok(paths) => {
            waits.clear(taker.member)?;
            Ok(paths)
        }
        Err(refusal) => {
            let wait = waits.wait(taker.member, Some(entry), &refusal, now)?;
            let kept = match refusal.kept.is_empty() {
                true => String::new(),
                false => format!("; kept {}", refusal.kept.join("; ")),
            };
            bail!(
                "{}{kept}. Commit your work so far, then end your turn: loopherd waits on the \
                 lock and tells you once it frees, to run `loopherd lock {entry}` again.",
                wait.held()
            )
        }
    }
}

fn stamp(at: SystemTime) -> String {
    humantime::format_rfc3339_seconds(at).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lfs_lock::fake::{FakeLfs, committed_repo};

    const NOW: Duration = Duration::from_secs(1_797_000_000);

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + NOW
    }

    fn taker<'a>(member: &'a str) -> Taker<'a> {
        Taker { herd: "h", member }
    }

    #[test]
    fn a_member_refused_a_lock_is_told_to_commit_and_end_its_turn_and_recorded_waiting() {
        let repo = committed_repo(&[(".gitattributes", "*.psd lockable\n"), ("a.psd", "x")]);
        let state = tempfile::tempdir().unwrap();
        let waits = LockWaits::in_dir(state.path(), "h");
        let server = FakeLfs::new("o");
        server.as_user("them").lock("a.psd").unwrap();
        let me = server.as_user("me");

        let refused = lock(
            &me,
            state.path(),
            &waits,
            repo.path(),
            "*.psd",
            taker("lh-2"),
            now(),
        )
        .unwrap_err()
        .to_string();

        assert_eq!(
            refused,
            "a.psd is held by them since 2026-12-17T10:00:01Z. Commit your work so far, then \
             end your turn: loopherd waits on the lock and tells you once it frees, to run \
             `loopherd lock *.psd` again."
        );
        let waiting = waits.get("lh-2").unwrap().unwrap();
        assert_eq!(
            (
                waiting.path.as_str(),
                waiting.retry.as_deref(),
                waiting.holder.as_str()
            ),
            ("a.psd", Some("*.psd"), "them")
        );
    }

    fn card_waiting(state: &Path, server: &FakeLfs) -> LockWaits {
        let waits = LockWaits::in_dir(state, "h");
        let refusal = Refusal {
            path: "a.psd".into(),
            holder: "them".into(),
            since: String::new(),
            kept: vec![],
        };
        server.as_user("them").lock("a.psd").unwrap();
        waits.wait("zpr-1", None, &refusal, now()).unwrap();
        waits
    }

    fn at(secs: u64) -> SystemTime {
        now() + Duration::from_secs(secs)
    }

    fn freed(waits: &LockWaits, server: &FakeLfs, secs: u64) -> Vec<String> {
        let me = server.as_user("me");
        let freed = poll(waits, &me, at(secs)).unwrap();
        freed.into_iter().map(|w| w.name).collect()
    }

    #[test]
    fn a_wait_is_polled_after_30s_then_backs_off_doubling_to_10_minutes() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let waits = card_waiting(state.path(), &server);
        let lists = || {
            server
                .calls()
                .iter()
                .filter(|c| c.starts_with("list"))
                .count()
        };
        let mut polls = vec![];
        for secs in 0..=1800 {
            let before = lists();
            freed(&waits, &server, secs);
            if lists() > before {
                polls.push(secs);
            }
        }

        assert_eq!(polls, [30, 90, 210, 450, 930, 1530]);
        assert_eq!(waits.get("zpr-1").unwrap().unwrap().backoff, 600);
    }

    #[test]
    fn a_wait_whose_path_frees_is_polled_free_and_kept_until_cleared() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let waits = card_waiting(state.path(), &server);
        server.as_user("them").unlock("L1").unwrap();

        let early = freed(&waits, &server, 29);
        let due = freed(&waits, &server, 30);

        assert_eq!(early, Vec::<String>::new());
        assert_eq!(due, ["zpr-1"]);
        assert!(waits.get("zpr-1").unwrap().is_some());
    }

    #[test]
    fn a_member_granted_a_lock_has_no_wait() {
        let repo = committed_repo(&[(".gitattributes", "*.psd lockable\n"), ("a.psd", "x")]);
        let state = tempfile::tempdir().unwrap();
        let waits = LockWaits::in_dir(state.path(), "h");
        let server = FakeLfs::new("o");
        let them = server.as_user("them");
        them.lock("a.psd").unwrap();
        let me = server.as_user("me");
        lock(
            &me,
            state.path(),
            &waits,
            repo.path(),
            "a.psd",
            taker("lh-2"),
            now(),
        )
        .unwrap_err();
        them.unlock("L1").unwrap();

        let locked = lock(
            &me,
            state.path(),
            &waits,
            repo.path(),
            "a.psd",
            taker("lh-2"),
            now(),
        );

        assert_eq!(locked.unwrap(), ["a.psd"]);
        assert_eq!(waits.all().unwrap(), []);
    }
}
