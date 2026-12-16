//! A log held in memory and journaled to `<dir>/<herd>.jsonl`, one line per event or compaction, so a restart folds the same log back.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::herd_log::{Appended, Event, Fold, HerdLog, InProcessLog, LogError, Snapshot};
use crate::platform::{self, Create};

type Journals = BTreeMap<String, File>;

const MAX_JOURNAL_NAME: usize = 200;

pub struct JournaledLog {
    dir: PathBuf,
    memory: InProcessLog,
    journals: Mutex<Journals>,
    broken: AtomicBool,
    _lock: DirLock,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Compact { compact: u64 },
    Event { write_id: String, body: Value },
}

impl JournaledLog {
    /// Takes the directory's lock for this process, so a second authority on it is refused.
    pub fn open(dir: &Path, fold: Fold) -> Result<Self> {
        platform::create_private_dir_all(dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let lock = lock_dir(dir)?;
        let log = JournaledLog {
            dir: dir.to_path_buf(),
            memory: InProcessLog::new(fold),
            journals: Mutex::default(),
            broken: AtomicBool::new(false),
            _lock: lock,
        };
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let herd = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".jsonl"));
            if let Some(herd) = herd {
                log.replay(herd, &path)?;
            }
        }
        Ok(log)
    }

    /// Replays `path`'s lines. A last line cut short by a crash is dropped, or terminated when it is whole.
    fn replay(&self, herd: &str, path: &Path) -> Result<()> {
        let text = fs::read_to_string(path).with_context(|| path.display().to_string())?;
        let mut kept = 0;
        for (number, raw) in text.split_inclusive('\n').enumerate() {
            let complete = raw.ends_with('\n');
            let parsed = serde_json::from_str::<Line>(raw.trim_end_matches('\n'));
            match (parsed, complete) {
                (Ok(line), _) => {
                    self.apply(herd, line)
                        .with_context(|| format!("{}:{}", path.display(), number + 1))?;
                    if !complete {
                        OpenOptions::new()
                            .append(true)
                            .open(path)?
                            .write_all(b"\n")?;
                    }
                    kept += raw.len();
                }
                (Err(_), false) => {
                    OpenOptions::new()
                        .write(true)
                        .open(path)?
                        .set_len(kept as u64)?;
                    break;
                }
                (Err(e), true) => {
                    return Err(anyhow!("{}:{}: {e}", path.display(), number + 1));
                }
            }
        }
        Ok(())
    }

    fn apply(&self, herd: &str, line: Line) -> Result<()> {
        match line {
            Line::Compact { compact } => self
                .memory
                .compact(herd, compact)
                .map_err(|e| anyhow!("{e}")),
            Line::Event { write_id, body } => match self.memory.append(herd, &write_id, body) {
                Ok(Appended::New(_)) => Ok(()),
                other => bail!("replay gave {other:?}"),
            },
        }
    }

    fn write_line(&self, journals: &mut Journals, herd: &str, line: &Line) -> Result<(), LogError> {
        if !journals.contains_key(herd) {
            let file = self.open_journal(herd).map_err(storage)?;
            journals.insert(herd.to_string(), file);
        }
        let mut text = serde_json::to_string(line).map_err(storage)?;
        text.push('\n');
        let file = journals.get_mut(herd).expect("inserted above");
        file.write_all(text.as_bytes()).map_err(storage)?;
        file.sync_data().map_err(storage)
    }

    fn open_journal(&self, herd: &str) -> std::io::Result<File> {
        let mut options = OpenOptions::new();
        options.append(true);
        platform::open_with_mode(
            &mut options,
            &self.dir.join(format!("{herd}.jsonl")),
            0o600,
            Create::IfMissing,
        )
    }

    /// Holds the journals for one operation, so no reader sees an event before its journal line is down.
    fn guard(&self) -> Result<MutexGuard<'_, Journals>, LogError> {
        let journals = self.journals.lock().unwrap();
        self.check_intact()?;
        Ok(journals)
    }

    /// Once a journal write fails, memory holds an event disk doesn't, so every read and write is refused until restart.
    fn check_intact(&self) -> Result<(), LogError> {
        match self.broken.load(Ordering::SeqCst) {
            true => Err(LogError::Internal(
                "a journal write failed; restart the authority".into(),
            )),
            false => Ok(()),
        }
    }

    /// On a case-insensitive filesystem `Web` and `web` share one journal file, so a second spelling is refused.
    fn refuse_case_twin(&self, journals: &Journals, herd: &str) -> Result<(), LogError> {
        if journals.contains_key(herd) {
            return Ok(());
        }
        let folded = herd.to_lowercase();
        let entries = fs::read_dir(&self.dir).map_err(storage)?;
        let twin = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(".jsonl").map(str::to_string))
            .any(|stem| stem != herd && stem.to_lowercase() == folded);
        match twin {
            true => Err(LogError::BadHerdName(herd.into())),
            false => Ok(()),
        }
    }

    fn journal(&self, journals: &mut Journals, herd: &str, line: &Line) -> Result<(), LogError> {
        self.write_line(journals, herd, line)
            .inspect_err(|_| self.broken.store(true, Ordering::SeqCst))
    }
}

/// Directories this process serves. An `fcntl` lock belongs to the process, so this set refuses a second authority in it.
static SERVING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// An exclusive lock on a directory, released when dropped.
struct DirLock {
    dir: PathBuf,
    file: Option<File>,
}

impl Drop for DirLock {
    fn drop(&mut self) {
        // Closing the file releases this process's `fcntl` lock, so it closes before the directory leaves SERVING.
        drop(self.file.take());
        SERVING.lock().unwrap().remove(&self.dir);
    }
}

fn lock_dir(dir: &Path) -> Result<DirLock> {
    let dir = fs::canonicalize(dir)?;
    if !SERVING.lock().unwrap().insert(dir.clone()) {
        bail!("another authority is serving {}", dir.display());
    }
    let mut lock = DirLock { dir, file: None };
    lock.file = Some(acquire(&lock.dir)?);
    Ok(lock)
}

fn acquire(dir: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true);
    let file = platform::open_with_mode(&mut options, &dir.join(".lock"), 0o600, Create::IfMissing)
        .with_context(|| format!("open the lock in {}", dir.display()))?;
    if try_lock_file(&file).with_context(|| format!("lock {}", dir.display()))? {
        return Ok(file);
    }
    bail!("another authority is serving {}", dir.display())
}

/// `flock` would tie the lock to a file description that a child forked while the lock is held keeps after drop, so `fcntl` is used.
#[cfg(unix)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    // SAFETY: an all-zero `flock` is valid, and the fields set here are the ones `F_SETLK` reads.
    let mut whole: libc::flock = unsafe { std::mem::zeroed() };
    whole.l_type = libc::F_WRLCK as _;
    whole.l_whence = libc::SEEK_SET as _;
    // SAFETY: `file` is open for the call, and `whole` outlives it.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &whole) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES) => Ok(false),
        _ => Err(e),
    }
}

#[cfg(windows)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether a herd's name can name its journal file on every platform.
fn journal_name(herd: &str) -> bool {
    herd.len() <= MAX_JOURNAL_NAME
        && herd
            .chars()
            .all(|c| !c.is_control() && !"\\/:*?\"<>|".contains(c))
}

fn storage(e: impl std::fmt::Display) -> LogError {
    LogError::Internal(e.to_string())
}

impl HerdLog for JournaledLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        if !journal_name(herd) {
            return Err(LogError::BadHerdName(herd.into()));
        }
        let mut journals = self.guard()?;
        self.refuse_case_twin(&journals, herd)?;
        let outcome = self.memory.append(herd, write_id, body.clone())?;
        if let Appended::New(_) = outcome {
            let line = Line::Event {
                write_id: write_id.to_string(),
                body,
            };
            self.journal(&mut journals, herd, &line)?;
        }
        Ok(outcome)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        let _guard = self.guard()?;
        self.memory.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        let _guard = self.guard()?;
        self.memory.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        let _guard = self.guard()?;
        self.memory.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        if !journal_name(herd) {
            return Err(LogError::BadHerdName(herd.into()));
        }
        let mut journals = self.guard()?;
        self.refuse_case_twin(&journals, herd)?;
        self.memory.compact(herd, through)?;
        self.journal(&mut journals, herd, &Line::Compact { compact: through })
    }
}
