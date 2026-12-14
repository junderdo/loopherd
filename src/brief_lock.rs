//! The brief locks as flocks on files in the state dir.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::authority::{Held, Locks};
use crate::lock::Lock;

/// How long [`Locks::feed`] waits out another holder, which outlasts a
/// lead's watch probing it.
pub const FEED_GRACE: Duration = Duration::from_secs(1);

/// Why [`Locks::feed`] failed when another held the lock.
pub const FEED_RUNNING: &str = "feed, add or release already running; retry once it ends";

/// The state dir's `locks/`, holding every brief lock but the feed lock.
pub fn dir_in(state: &Path) -> PathBuf {
    state.join("locks")
}

#[derive(Clone)]
pub struct FileLocks {
    state: PathBuf,
}

impl FileLocks {
    pub fn new(state: &Path) -> FileLocks {
        FileLocks {
            state: state.to_path_buf(),
        }
    }

    fn feed_path(&self) -> PathBuf {
        self.state.join("feed.lock")
    }

    fn feed_lock(&self) -> Result<Lock> {
        let path = self.feed_path();
        let file = create(&path)?;
        match Lock::wait(file, FEED_GRACE) {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => anyhow::bail!(FEED_RUNNING),
            locked => locked.with_context(|| format!("lock {}", path.display())),
        }
    }
}

impl Locks for FileLocks {
    fn feed(&self) -> Result<Held> {
        self.feed_lock().map(Held::new)
    }

    fn feeding(&self) -> Result<bool> {
        let path = self.feed_path();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
        };
        let free = Lock::try_take(file).with_context(|| format!("lock {}", path.display()))?;
        Ok(free.is_none())
    }

    fn after_merge(&self, bound: Duration) -> Result<Held> {
        let path = dir_in(&self.state).join("after-merge.lock");
        let file = create(&path)?;
        let lock = Lock::wait(file, bound).with_context(|| format!("lock {}", path.display()))?;
        Ok(Held::new(lock))
    }

    fn revive(&self, bound: Duration) -> Result<Held> {
        // Beside the mailboxes, where it has always been.
        let path = self.state.join("reports").join("revive.lock");
        let file = create(&path)?;
        let given_up = Instant::now() + bound;
        let mut said = false;
        loop {
            let attempt = file
                .try_clone()
                .with_context(|| format!("open {}", path.display()))?;
            if let Some(lock) =
                Lock::try_take(attempt).with_context(|| format!("lock {}", path.display()))?
            {
                return Ok(Held::new(lock));
            }
            if Instant::now() >= given_up {
                anyhow::bail!(
                    "another revive is still running after {} ({}); retry once it ends",
                    humantime::format_duration(bound),
                    path.display()
                );
            }
            if !said {
                eprintln!("waiting for another revive ({})", path.display());
                said = true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Opens `path` for locking, making its dir first.
fn create(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    crate::lock::open(path).with_context(|| format!("open {}", path.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_feed_lock_frees_it_while_a_spawning_thread_holds_a_copy() {
        let state = tempfile::tempdir().unwrap();
        let locks = FileLocks::new(state.path());
        let first = locks.feed_lock().unwrap();
        // A child forked by another test thread holds this copy until it execs.
        let _inherited = first.try_clone().unwrap();
        drop(first);
        locks.feed().unwrap();
    }
}
