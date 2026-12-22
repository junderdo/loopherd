//! A log held in memory and journaled to `<dir>/<stem>.journal`, one line per event or compaction, so a restart folds the same log back.
//!
//! A journal's stem is its herd's name with every byte but `a-z 0-9 - _ .` written `%XX` (uppercase hex),
//! so no two herds share a file whatever the filesystem folds, and no stem is a name Windows reserves.
//! A `<herd>.jsonl` from before escaping names its herd literally, and that herd keeps writing to it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(target_os = "macos")]
use unicode_normalization::UnicodeNormalization;

use crate::herd_log::{Appended, Event, Fold, HerdLog, InProcessLog, LogError, Snapshot};
use crate::lock::{self, Lock};
use crate::platform::{self, Create};

const MAX_HERD_NAME: usize = 200;
const MAX_STEM: usize = 240;
const ESCAPED: &str = "journal";
const LITERAL: &str = "jsonl";
const LOCK_FILE: &str = ".lock";
const LOCK_POLL: Duration = Duration::from_millis(20);
/// Held by whoever opens or probes the log without serving it, so its holder knows that a held `LOCK_FILE` means `serve`.
const TURN_FILE: &str = ".unserved.lock";
const TURN_WAIT: Duration = Duration::from_secs(4);
const WINDOWS_DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];

/// The herds that have a journal file, each by the path its writes go to.
#[derive(Default)]
struct Journals {
    held: BTreeMap<String, Journal>,
    /// Each held herd's lowercase spelling, so a new herd differing only in case is refused.
    folded: BTreeMap<String, String>,
}

struct Journal {
    path: PathBuf,
    file: Option<File>,
}

pub struct JournaledLog {
    dir: PathBuf,
    memory: InProcessLog,
    journals: Mutex<Journals>,
    broken: AtomicBool,
    _lock: DirLock,
    /// Kept until `_lock`, dropped before it, is free again.
    _turn: Option<Lock>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Compact { compact: u64 },
    Event { write_id: String, body: Value },
}

impl JournaledLog {
    /// Takes the directory's lock for this process, so a second authority on it is refused.
    #[cfg(test)]
    pub fn open(dir: &Path, fold: Fold) -> Result<Self> {
        Self::open_within(dir, fold, Duration::ZERO)
    }

    /// Opens the log to serve it, waiting up to `wait` for a reserve that is
    /// reading it; refuses while another authority serves it.
    pub fn open_within(dir: &Path, fold: Fold, wait: Duration) -> Result<Self> {
        create(dir)?;
        let deadline = Instant::now() + wait;
        loop {
            match lock_dir(dir)? {
                Some(lock) => return Self::replayed(dir, fold, lock, None),
                None if Instant::now() >= deadline => {
                    bail!("another authority is serving {}", dir.display())
                }
                None => std::thread::sleep(LOCK_POLL),
            }
        }
    }

    /// Opens the log for this machine's own reserve while no authority serves
    /// it, after any other reserve or probe here; `None` while one does.
    pub fn open_unserved(dir: &Path, fold: Fold) -> Result<Option<Self>> {
        create(dir)?;
        let turn = wait_turn(dir, open_turn(dir))?;
        lock_dir(dir)?
            .map(|lock| Self::replayed(dir, fold, lock, Some(turn)))
            .transpose()
    }

    fn replayed(dir: &Path, fold: Fold, lock: DirLock, turn: Option<Lock>) -> Result<Self> {
        let log = JournaledLog {
            dir: dir.to_path_buf(),
            memory: InProcessLog::new(fold),
            journals: Mutex::default(),
            broken: AtomicBool::new(false),
            _lock: lock,
            _turn: turn,
        };
        let mut journals = Journals::default();
        let listed = fs::read_dir(dir).with_context(|| format!("list {}", dir.display()))?;
        for entry in listed {
            let path = entry
                .with_context(|| format!("list {}", dir.display()))?
                .path();
            let Some(herd) = herd_of(&path)? else {
                continue;
            };
            if let Some(other) = journals.held.get(&herd) {
                bail!(
                    "{} and {} both journal the herd {herd:?}; keep one",
                    other.path.display(),
                    path.display()
                );
            }
            log.replay(&herd, &path)?;
            // A crash between opening a new herd's journal and its first line leaves it empty, naming a herd memory never held.
            if fs::metadata(&path)?.len() == 0 {
                fs::remove_file(&path).with_context(|| path.display().to_string())?;
                continue;
            }
            journals.hold(herd, path, None);
        }
        *log.journals.lock().unwrap() = journals;
        Ok(log)
    }

    #[cfg(test)]
    pub(super) fn lock_file(&self) -> &File {
        self._lock
            .file
            .as_ref()
            .expect("a served dir holds its lock file")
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
                (Err(e), false) if serde_json::from_str::<Value>(raw).is_ok() => {
                    return Err(anyhow!("{}:{}: {e}", path.display(), number + 1));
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

    /// Opens `herd`'s journal before memory is touched, so a failure here changes nothing; says whether the herd is new.
    fn open_journal(&self, journals: &mut Journals, herd: &str) -> Result<bool, LogError> {
        if let Some(Journal { file: Some(_), .. }) = journals.held.get(herd) {
            return Ok(false);
        }
        let (path, create) = match journals.held.get(herd) {
            Some(journal) => (journal.path.clone(), Create::Never),
            None => {
                let stem = file_stem(herd);
                if stem.len() > MAX_STEM {
                    return Err(LogError::BadHerdName(herd.into()));
                }
                (self.dir.join(format!("{stem}.{ESCAPED}")), Create::New)
            }
        };
        let mut options = OpenOptions::new();
        options.append(true);
        let file = platform::open_with_mode(&mut options, &path, 0o600, create)
            .map_err(|e| storage(format!("open {}: {e}", path.display())))?;
        let new = create == Create::New;
        journals.hold(herd.to_string(), path, Some(file));
        Ok(new)
    }

    /// Runs `change` on memory once the journal is open; a new herd's empty journal goes again if memory refuses.
    fn change<T>(
        &self,
        journals: &mut Journals,
        herd: &str,
        change: impl FnOnce() -> Result<T, LogError>,
    ) -> Result<T, LogError> {
        let new = self.open_journal(journals, herd)?;
        change().inspect_err(|_| {
            if new {
                journals.forget(herd);
            }
        })
    }

    fn write_line(journals: &mut Journals, herd: &str, line: &Line) -> Result<(), LogError> {
        let mut text = serde_json::to_string(line).map_err(storage)?;
        text.push('\n');
        let file = journals
            .held
            .get_mut(herd)
            .and_then(|journal| journal.file.as_mut())
            .ok_or_else(|| storage(format!("{herd}'s journal is not open")))?;
        file.write_all(text.as_bytes()).map_err(storage)?;
        file.sync_data().map_err(storage)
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

    fn journal(&self, journals: &mut Journals, herd: &str, line: &Line) -> Result<(), LogError> {
        Self::write_line(journals, herd, line)
            .inspect_err(|_| self.broken.store(true, Ordering::SeqCst))
    }
}

impl Journals {
    fn hold(&mut self, herd: String, path: PathBuf, file: Option<File>) {
        self.folded
            .entry(herd.to_lowercase())
            .or_insert_with(|| herd.clone());
        self.held.insert(herd, Journal { path, file });
    }

    fn forget(&mut self, herd: &str) {
        if let Some(journal) = self.held.remove(herd) {
            drop(journal.file);
            let _ = fs::remove_file(&journal.path);
        }
        if self.folded.get(&herd.to_lowercase()).map(String::as_str) == Some(herd) {
            self.folded.remove(&herd.to_lowercase());
        }
    }

    /// A herd whose name differs only in case from a held one's is refused, though their files differ, on every platform.
    fn refuse_case_twin(&self, herd: &str) -> Result<(), LogError> {
        if self.held.contains_key(herd) {
            return Ok(());
        }
        match self.folded.get(&herd.to_lowercase()) {
            Some(held) => Err(LogError::CaseTwin {
                herd: herd.into(),
                held: held.clone(),
            }),
            None => Ok(()),
        }
    }
}

/// `herd`'s journal file name, less `.jsonl`.
fn file_stem(herd: &str) -> String {
    let mut stem = String::with_capacity(herd.len());
    for byte in herd.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => stem.push(byte as char),
            _ => write!(stem, "%{byte:02X}").expect("a String takes any write"),
        }
    }
    // Windows drops a trailing dot, and reserves a device's name whatever extension follows it.
    if stem.ends_with('.') {
        stem.pop();
        stem.push_str("%2E");
    }
    let base = stem.split('.').next().unwrap_or_default();
    if windows_device(base) {
        let first = stem.remove(0);
        stem.insert_str(0, &format!("%{:02X}", first as u8));
    }
    stem
}

fn windows_device(base: &str) -> bool {
    let numbered = |prefix: &str| {
        base.strip_prefix(prefix)
            .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    };
    WINDOWS_DEVICES.contains(&base) || numbered("com") || numbered("lpt")
}

/// The herd the journal at `path` holds, or `None` for a file that is no journal.
fn herd_of(path: &Path) -> Result<Option<String>> {
    let extension = path.extension().and_then(|ext| ext.to_str());
    if extension != Some(ESCAPED) && extension != Some(LITERAL) {
        return Ok(None);
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        bail!(
            "{} is not a UTF-8 name, so it names no herd",
            path.display()
        );
    };
    if extension == Some(LITERAL) {
        return Ok(Some(literal_herd(stem)));
    }
    match super::http::percent_decode(stem) {
        Some(herd) if file_stem(&herd) == stem => Ok(Some(herd)),
        _ => bail!(
            "{} is not a journal name this authority writes; move it aside",
            path.display()
        ),
    }
}

/// Directories this process serves. An `fcntl` lock belongs to the process, so this set refuses a second authority in it.
static SERVING: Mutex<BTreeSet<DirKey>> = Mutex::new(BTreeSet::new());

/// A directory's device and inode, so two spellings of one directory, as a case-insensitive filesystem allows, are one key.
#[cfg(unix)]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DirKey(u64, u64);

/// Windows' lock is per handle, so a second open in this process is refused by the lock itself whatever this key.
#[cfg(windows)]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DirKey(PathBuf);

#[cfg(unix)]
fn dir_key(dir: &Path) -> std::io::Result<DirKey> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(dir)?;
    Ok(DirKey(meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn dir_key(dir: &Path) -> std::io::Result<DirKey> {
    fs::canonicalize(dir).map(DirKey)
}

/// An exclusive lock on a directory, released when dropped.
struct DirLock {
    key: DirKey,
    file: Option<File>,
}

impl Drop for DirLock {
    fn drop(&mut self) {
        // Closing the file releases this process's `fcntl` lock, so it closes before the directory leaves SERVING.
        drop(self.file.take());
        SERVING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// Whether an authority, in this process or another, serves the log in `dir`.
pub fn is_served(dir: &Path) -> Result<bool> {
    let read = || format!("read {}", dir.display());
    let Some(key) = found(dir_key(dir)).with_context(read)? else {
        return Ok(false);
    };
    let _turn = match open_turn(dir) {
        // A reserve here couldn't open it either, so none can be holding the log.
        Err(e) if unwritable(&e) => None,
        opened => Some(wait_turn(dir, opened)?),
    };
    // Held past the probe: closing the lock file here would release a lock this process took meanwhile.
    let serving = SERVING.lock().unwrap_or_else(PoisonError::into_inner);
    if serving.contains(&key) {
        return Ok(true);
    }
    let opened = OpenOptions::new().write(true).open(dir.join(LOCK_FILE));
    let Some(file) = found(opened).with_context(read)? else {
        return Ok(false);
    };
    is_locked(&file).with_context(|| format!("check the lock in {}", dir.display()))
}

fn create(dir: &Path) -> Result<()> {
    platform::create_private_dir_all(dir).with_context(|| format!("create {}", dir.display()))
}

fn open_turn(dir: &Path) -> std::io::Result<File> {
    lock::open(&dir.join(TURN_FILE))
}

fn unwritable(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
    matches!(e.kind(), PermissionDenied | ReadOnlyFilesystem)
}

fn wait_turn(dir: &Path, opened: std::io::Result<File>) -> Result<Lock> {
    let path = dir.join(TURN_FILE);
    let file = opened.with_context(|| format!("open {}", path.display()))?;
    Lock::wait(file, TURN_WAIT).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut => anyhow!(
            "another loopherd on this machine, such as a feed, is still reading the authority's \
             log; nothing changed, and the next feed or doctor retries ({}: {e})",
            path.display()
        ),
        _ => anyhow!(e).context(format!("lock {}", path.display())),
    })
}

fn found<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `None` while another authority holds it.
fn lock_dir(dir: &Path) -> Result<Option<DirLock>> {
    let key = dir_key(dir).with_context(|| format!("read {}", dir.display()))?;
    if !SERVING.lock().unwrap().insert(key.clone()) {
        return Ok(None);
    }
    let mut lock = DirLock { key, file: None };
    lock.file = acquire(dir)?;
    Ok(lock.file.is_some().then_some(lock))
}

fn acquire(dir: &Path) -> Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.write(true);
    let file =
        platform::open_with_mode(&mut options, &dir.join(LOCK_FILE), 0o600, Create::IfMissing)
            .with_context(|| format!("open the lock in {}", dir.display()))?;
    let locked = try_lock_file(&file).with_context(|| format!("lock {}", dir.display()))?;
    Ok(locked.then_some(file))
}

/// `flock` would tie the lock to a file description that a child forked while the lock is held keeps after drop, so `fcntl` is used.
#[cfg(unix)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let whole = whole_file();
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

#[cfg(unix)]
fn whole_file() -> libc::flock {
    // SAFETY: an all-zero `flock` is valid, and the fields set here are the ones `fcntl` reads.
    let mut whole: libc::flock = unsafe { std::mem::zeroed() };
    whole.l_type = libc::F_WRLCK as _;
    whole.l_whence = libc::SEEK_SET as _;
    whole
}

/// Whether another process holds `file`'s lock, asked without taking it.
#[cfg(unix)]
fn is_locked(file: &File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let mut asked = whole_file();
    // SAFETY: `file` is open for the call, and `asked` outlives it.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut asked) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let free = libc::flock {
        l_type: libc::F_UNLCK as _,
        ..asked
    };
    Ok(asked.l_type != free.l_type)
}

/// Windows can only ask by taking the lock, which closing `file` lets go.
#[cfg(windows)]
fn is_locked(file: &File) -> std::io::Result<bool> {
    try_lock_file(file).map(|taken| !taken)
}

#[cfg(windows)]
fn try_lock_file(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// HFS+ lists every name in NFD, so there a herd's name is taken in NFC, the form its clients send.
#[cfg(target_os = "macos")]
fn literal_herd(stem: &str) -> String {
    stem.nfc().collect()
}

#[cfg(not(target_os = "macos"))]
fn literal_herd(stem: &str) -> String {
    stem.to_string()
}

/// Whether a herd's name can name its herd file on every platform; a new herd's escaped journal name is also capped at open.
pub fn is_journal_name(herd: &str) -> bool {
    herd.len() <= MAX_HERD_NAME
        && herd
            .chars()
            .all(|c| !c.is_control() && !"\\/:*?\"<>|".contains(c))
}

fn storage(e: impl std::fmt::Display) -> LogError {
    LogError::Internal(e.to_string())
}

impl HerdLog for JournaledLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        if !is_journal_name(herd) {
            return Err(LogError::BadHerdName(herd.into()));
        }
        let mut journals = self.guard()?;
        journals.refuse_case_twin(herd)?;
        let outcome = self.change(&mut journals, herd, || {
            self.memory.append(herd, write_id, body.clone())
        })?;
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
        let shared = {
            let _guard = self.guard()?;
            self.memory.shared_snapshot(herd)?
        };
        Ok(shared.into_owned())
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        let _guard = self.guard()?;
        self.memory.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        if !is_journal_name(herd) {
            return Err(LogError::BadHerdName(herd.into()));
        }
        let mut journals = self.guard()?;
        journals.refuse_case_twin(herd)?;
        self.change(&mut journals, herd, || self.memory.compact(herd, through))?;
        self.journal(&mut journals, herd, &Line::Compact { compact: through })
    }
}
