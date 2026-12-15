//! Exclusive locks that release the moment their guard drops. A holder records
//! itself in its lock file, so a waiter that gives up can name it.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::process::Procs;

/// How long to wait for a lock held only for a read and rewrite.
pub const BRIEF: Duration = Duration::from_secs(30);

/// The longest pause between tries in [`Lock::wait`].
const MAX_POLL: Duration = Duration::from_millis(50);

/// The most of a lock file read for its holder's record.
const RECORD_MAX: usize = 64;

/// An exclusive lock on a file, released when dropped.
#[derive(Debug)]
pub struct Lock {
    file: File,
    record: Record,
}

/// Where a [`Lock`] recorded its holder, cleared before it unlocks so a
/// waiter never names a holder that has let go.
#[derive(Debug)]
enum Record {
    None,
    InLock,
    Beside(File),
}

/// The process a lock file records as its holder. `start` is when it started,
/// as [`Procs::start`] gives it, so a reader can tell a reused pid; a
/// holder that couldn't read its own start leaves it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub start: Option<u64>,
}

/// Opens `path` as a lock file: created if missing, never truncated, so a
/// holder's record survives another opener, and readable for that record.
/// Refuses a symlink and anything but a plain file, since a holder writes
/// into it.
pub fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    let file = unfollowed(&mut options).open(path)?;
    if !file.metadata()?.is_file() {
        let plain = format!("{} isn't a plain file", path.display());
        return Err(io::Error::new(io::ErrorKind::InvalidInput, plain));
    }
    Ok(file)
}

/// `options` opening a symlink or reparse point itself, never its target,
/// and a FIFO without waiting for a writer.
fn unfollowed(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    return std::os::unix::fs::OpenOptionsExt::custom_flags(
        options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    return std::os::windows::fs::OpenOptionsExt::custom_flags(
        options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
}

impl Lock {
    /// Waits up to `bound` for `file`'s lock, then records this process in
    /// it; `file` holds nothing else. Gives up with a `TimedOut` error naming
    /// the holder the file records, while that process still runs. A file
    /// opened read-only is locked but not written, so it names no new holder.
    pub fn wait(file: File, bound: Duration) -> io::Result<Lock> {
        let mut lock = poll(file, bound, held_by)?;
        if write_record(&lock.file) {
            lock.record = Record::InLock;
        }
        Ok(lock)
    }

    /// Locks `file` and records this process in it, as [`Lock::wait`] does,
    /// or returns `None` at once if another holder has it.
    pub fn try_take(file: File) -> io::Result<Option<Lock>> {
        let mut taken = Lock::try_take_keeping_contents(file)?;
        if let Some(lock) = &mut taken
            && write_record(&lock.file)
        {
            lock.record = Record::InLock;
        }
        Ok(taken)
    }

    /// [`Lock::wait`] on `file`, open at `path`, whose data stays as it is:
    /// the holder records itself beside it in `<path>.holder.lock` instead.
    pub fn wait_keeping_contents(file: File, path: &Path, bound: Duration) -> io::Result<Lock> {
        let beside = holder_beside(path);
        let mut lock = poll(file, bound, |_| named(live_holder(&beside)))?;
        if let Ok(record) = open_beside(&beside, path)
            && write_record(&record)
        {
            lock.record = Record::Beside(record);
        }
        Ok(lock)
    }

    /// [`Lock::try_take`] on a file with data of its own, which stays as it is.
    pub fn try_take_keeping_contents(file: File) -> io::Result<Option<Lock>> {
        Ok(os::try_lock(&file)?.then(|| Lock {
            file,
            record: Record::None,
        }))
    }

    /// The locked file, still locked: whoever holds it, or a process it is
    /// passed to, keeps the lock until every copy closes.
    #[cfg(unix)]
    pub fn into_file(self) -> File {
        let lock = std::mem::ManuallyDrop::new(self);
        // SAFETY: `lock` is never dropped, so each field is read out exactly once.
        let (file, record) = unsafe { (std::ptr::read(&lock.file), std::ptr::read(&lock.record)) };
        drop(record);
        file
    }
}

/// Opens `beside` as [`open`] does, made with `like`'s mode, so a record
/// beside an owner-only file is owner-only too.
fn open_beside(beside: &Path, like: &Path) -> io::Result<File> {
    let mode = crate::platform::mode_of(like)?;
    let mut options = OpenOptions::new();
    options.truncate(false).read(true).write(true);
    let create = crate::platform::Create::IfMissing;
    crate::platform::open_with_mode(unfollowed(&mut options), beside, mode, create)
}

/// Where a file locked with its data kept records its holder.
fn holder_beside(path: &Path) -> std::path::PathBuf {
    let mut beside = path.as_os_str().to_owned();
    beside.push(".holder.lock");
    beside.into()
}

/// Writes this process's record into `file`, unless it is anything but a
/// plain file with one name: a lock file in a dir a worker can write may be
/// a link to a file of the human's. Whether it wrote it, so it is cleared.
fn write_record(file: &File) -> bool {
    if !single_plain_file(file) {
        return false;
    }
    static RECORD: OnceLock<String> = OnceLock::new();
    let record = RECORD.get_or_init(|| {
        let me = std::process::id();
        match crate::process::ProcFs.start(me) {
            Some(start) => format!("{me} {start}\n"),
            None => format!("{me}\n"),
        }
    });
    // Written over the old record before trimming it, so a reader never
    // sees the file empty; readers take only the first line.
    let written = crate::platform::write_all_at(file, record.as_bytes(), 0).is_ok();
    if written {
        let _ = file.set_len(record.len() as u64);
    }
    written
}

fn single_plain_file(file: &File) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    #[cfg(unix)]
    let links = std::os::unix::fs::MetadataExt::nlink(&meta);
    #[cfg(windows)]
    let links = crate::platform::file_id(file).map_or(0, |id| id.links);
    meta.is_file() && links == 1
}

fn poll(file: File, bound: Duration, holder: impl Fn(&File) -> String) -> io::Result<Lock> {
    let given_up = Instant::now() + bound;
    let mut pause = Duration::from_millis(1);
    loop {
        if os::try_lock(&file)? {
            return Ok(Lock {
                file,
                record: Record::None,
            });
        }
        let now = Instant::now();
        if now >= given_up {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "held past {}{}",
                    humantime::format_duration(bound),
                    holder(&file)
                ),
            ));
        }
        std::thread::sleep(pause.min(given_up - now));
        pause = (pause * 2).min(MAX_POLL);
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        match &self.record {
            Record::None => {}
            Record::InLock => {
                let _ = self.file.set_len(0);
            }
            Record::Beside(record) => {
                let _ = record.set_len(0);
            }
        }
        // Unlock before close: a child forked by another thread shares this open
        // file description until it execs, and closing alone leaves it locked.
        os::unlock(&self.file);
    }
}

/// ` by pid <n>` naming the holder `file` records, or `; holder not recorded`.
pub fn holder(file: &File) -> String {
    held_by(file)
}

fn held_by(file: &File) -> String {
    named(read_record(file).and_then(still_running))
}

/// The holder `file` records in its first [`RECORD_MAX`] bytes.
fn read_record(file: &File) -> Option<Holder> {
    let mut text = [0; RECORD_MAX];
    let mut read = 0;
    while read < text.len() {
        match crate::platform::read_at(file, &mut text[read..], read as u64) {
            Ok(0) | Err(_) => break,
            Ok(n) => read += n,
        }
    }
    parse(&String::from_utf8_lossy(&text[..read]))
}

fn named(holder: Option<u32>) -> String {
    match holder {
        Some(pid) => format!(" by pid {pid}"),
        None => "; holder not recorded".to_string(),
    }
}

/// The pid `path` records, while that process still runs: a record outlives
/// its holder, and a holder that couldn't write leaves its predecessor's.
pub fn live_holder(path: &Path) -> Option<u32> {
    recorded_holder(path).and_then(still_running)
}

/// `holder`'s pid if it still has its recorded start; a record from before
/// starts were recorded can't be checked, so it names no one.
fn still_running(holder: Holder) -> Option<u32> {
    let now = crate::process::ProcFs.start(holder.pid);
    (holder.start.is_some() && now == holder.start).then_some(holder.pid)
}

/// The holder `path` records, if it records one. A link, FIFO or anything
/// but a plain file records none, since a worker may plant one to hang the reader.
pub fn recorded_holder(path: &Path) -> Option<Holder> {
    let file = unfollowed(OpenOptions::new().read(true)).open(path).ok()?;
    file.metadata()
        .ok()?
        .is_file()
        .then(|| read_record(&file))?
}

/// The first line's `<pid>` or `<pid> <start>`; a holder from before starts
/// were recorded wrote the pid alone.
fn parse(record: &str) -> Option<Holder> {
    let line = record.lines().next()?;
    let mut fields = line.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let start = match fields.next() {
        Some(start) => Some(start.parse().ok()?),
        None => None,
    };
    fields.next().is_none().then_some(Holder { pid, start })
}

#[cfg(unix)]
mod os {
    use std::fs::{File, TryLockError};
    use std::io;

    pub fn try_lock(file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn unlock(file: &File) {
        let _ = file.unlock();
    }
}

/// Windows locks are mandatory, so locking the contents would hide the
/// holder's record and a data file's bytes from every other reader. Each lock
/// takes one byte past any end a file reaches instead.
#[cfg(windows)]
mod os {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    const LOCKED_BYTE: u64 = i64::MAX as u64 - 1;

    fn at_locked_byte() -> OVERLAPPED {
        // SAFETY: OVERLAPPED is plain data, valid all zeroes.
        let mut at: OVERLAPPED = unsafe { std::mem::zeroed() };
        at.Anonymous.Anonymous.Offset = LOCKED_BYTE as u32;
        at.Anonymous.Anonymous.OffsetHigh = (LOCKED_BYTE >> 32) as u32;
        at
    }

    pub fn try_lock(file: &File) -> io::Result<bool> {
        let mut at = at_locked_byte();
        let flags = LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY;
        // SAFETY: `file` keeps its handle open for the call, and the handle is
        // synchronous, so `at` is done with when the call returns.
        if unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut at) } != 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(code) if code == ERROR_LOCK_VIOLATION as i32 => Ok(false),
            _ => Err(e),
        }
    }

    pub fn unlock(file: &File) {
        let mut at = at_locked_byte();
        // SAFETY: as in `try_lock`.
        unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut at) };
    }
}

impl Deref for Lock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl DerefMut for Lock {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_at(path: &Path) -> File {
        open(path).unwrap()
    }

    #[test]
    fn a_held_lock_refuses_a_try_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = Lock::try_take(open_at(&path)).unwrap().unwrap();
        assert!(Lock::try_take(open_at(&path)).unwrap().is_none());
        drop(first);
        assert!(Lock::try_take(open_at(&path)).unwrap().is_some());
    }

    #[test]
    fn wait_blocks_until_the_holder_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = Lock::wait(open_at(&path), BRIEF).unwrap();
        let waiter = {
            let path = path.clone();
            std::thread::spawn(move || Lock::wait(open_at(&path), BRIEF).unwrap())
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        drop(first);
        waiter.join().unwrap();
    }

    #[test]
    fn dropping_frees_it_while_a_spawning_thread_holds_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = Lock::wait(open_at(&path), BRIEF).unwrap();
        // A child forked by another thread holds this copy until it execs.
        let _inherited = first.try_clone().unwrap();
        drop(first);
        assert!(Lock::try_take(open_at(&path)).unwrap().is_some());
    }

    #[test]
    fn wait_gives_up_after_its_bound_and_names_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let _held = Lock::try_take(open_at(&path)).unwrap().unwrap();

        let started = Instant::now();
        let e = Lock::wait(open_at(&path), Duration::from_millis(100)).unwrap_err();

        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let expected = format!("held past 100ms by pid {}", std::process::id());
        assert_eq!(e.to_string(), expected);
    }

    /// Holds `path` without recording, as a holder that wrote `record` would.
    fn held_as(path: &Path, record: &str) -> Lock {
        std::fs::write(path, record).unwrap();
        Lock::try_take_keeping_contents(File::open(path).unwrap())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_wait_past_its_bound_names_the_pid_the_holder_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let me = std::process::id();
        let start = crate::process::ProcFs.start(me).unwrap();
        let _held = held_as(&path, &format!("{me} {start}\n"));

        let e = Lock::wait(open_at(&path), Duration::from_millis(50)).unwrap_err();

        assert_eq!(e.to_string(), format!("held past 50ms by pid {me}"));
    }

    #[test]
    fn a_record_left_by_an_ended_holder_names_no_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let me = std::process::id();
        let start = crate::process::ProcFs.start(me).unwrap();
        let _held = held_as(&path, &format!("{me} {}\n", start + 1));

        let e = Lock::wait(open_at(&path), Duration::from_millis(50)).unwrap_err();

        assert_eq!(e.to_string(), "held past 50ms; holder not recorded");
    }

    #[test]
    fn a_record_without_a_start_names_no_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let _held = held_as(&path, &format!("{}\n", std::process::id()));

        let e = Lock::wait(open_at(&path), Duration::from_millis(50)).unwrap_err();

        assert_eq!(e.to_string(), "held past 50ms; holder not recorded");
    }

    #[test]
    fn a_holder_that_released_the_lock_is_not_named_by_its_successor_s_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        drop(Lock::try_take(open_at(&path)).unwrap().unwrap());
        let _unrecorded = Lock::try_take_keeping_contents(open_at(&path))
            .unwrap()
            .unwrap();

        let e = Lock::wait(open_at(&path), Duration::from_millis(50)).unwrap_err();

        assert_eq!(e.to_string(), "held past 50ms; holder not recorded");
    }

    #[test]
    fn a_holder_beside_that_released_the_lock_is_not_named_by_its_successor_s_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox");
        std::fs::write(&path, "line one\n").unwrap();
        drop(Lock::wait_keeping_contents(open_at(&path), &path, BRIEF).unwrap());
        let _unrecorded = Lock::try_take_keeping_contents(open_at(&path))
            .unwrap()
            .unwrap();

        let e = Lock::wait_keeping_contents(open_at(&path), &path, Duration::from_millis(50))
            .unwrap_err();

        assert_eq!(e.to_string(), "held past 50ms; holder not recorded");
    }

    /// Waits past a held `mailbox` whose holder file is what `plant` makes,
    /// on another thread, so a hang fails the test rather than stalling it.
    #[cfg(unix)]
    fn wait_past_a_planted_holder(plant: impl FnOnce(&Path)) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox");
        std::fs::write(&path, "line one\n").unwrap();
        plant(&dir.path().join("mailbox.holder.lock"));
        let _held = Lock::try_take_keeping_contents(open_at(&path))
            .unwrap()
            .unwrap();

        let (sent, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let waited = Lock::wait_keeping_contents(open_at(&path), &path, Duration::ZERO);
            let _ = sent.send(waited.unwrap_err().to_string());
        });
        got.recv_timeout(Duration::from_secs(5))
            .expect("the timeout hung reading the holder record")
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_planted_as_the_holder_record_still_lets_the_wait_time_out() {
        let said = wait_past_a_planted_holder(|at| {
            let c_path = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: mkfifo only reads a C string the call borrows.
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        });

        assert_eq!(said, "held past 0s; holder not recorded");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_dev_zero_planted_as_the_holder_record_still_lets_the_wait_time_out() {
        let said = wait_past_a_planted_holder(|at| {
            std::os::unix::fs::symlink("/dev/zero", at).unwrap();
        });

        assert_eq!(said, "held past 0s; holder not recorded");
    }

    #[test]
    fn a_holder_that_recorded_nothing_is_said_to_be_unrecorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        open_at(&path);
        let _held = Lock::try_take(File::open(&path).unwrap()).unwrap().unwrap();

        let e = Lock::wait(open_at(&path), Duration::from_millis(50)).unwrap_err();

        assert_eq!(e.to_string(), "held past 50ms; holder not recorded");
    }

    #[test]
    fn a_taken_lock_records_this_process_over_a_longer_stale_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        std::fs::write(&path, "a much longer stale record\n").unwrap();

        let _held = Lock::try_take(open_at(&path)).unwrap().unwrap();

        let me = std::process::id();
        let start = crate::process::ProcFs.start(me);
        assert_eq!(recorded_holder(&path), Some(Holder { pid: me, start }));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1, "{text:?}");
    }

    #[test]
    fn a_record_without_a_start_names_its_pid_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        std::fs::write(&path, "4242\n").unwrap();

        let holder = recorded_holder(&path);

        assert_eq!(
            holder,
            Some(Holder {
                pid: 4242,
                start: None
            })
        );
    }

    #[test]
    fn a_lock_kept_with_its_contents_leaves_them_unchanged_and_records_its_holder_beside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox");
        std::fs::write(&path, "line one\n").unwrap();

        let _held = Lock::wait_keeping_contents(open_at(&path), &path, BRIEF).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "line one\n");
        let beside = dir.path().join("mailbox.holder.lock");
        let me = std::process::id();
        let start = crate::process::ProcFs.start(me);
        assert_eq!(recorded_holder(&beside), Some(Holder { pid: me, start }));
    }

    #[test]
    fn a_wait_on_a_file_kept_with_its_contents_names_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox");
        std::fs::write(&path, "line one\n").unwrap();
        let _held = Lock::wait_keeping_contents(open_at(&path), &path, BRIEF).unwrap();

        let e = Lock::wait_keeping_contents(open_at(&path), &path, Duration::from_millis(50))
            .unwrap_err();

        let expected = format!("held past 50ms by pid {}", std::process::id());
        assert_eq!(e.to_string(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "line one\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_holder_file_linked_elsewhere_is_left_unwritten_and_the_lock_still_taken() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        std::fs::write(&target, "{\"keep\": true}\n").unwrap();
        let path = dir.path().join("mailbox");
        std::fs::write(&path, "line one\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("mailbox.holder.lock")).unwrap();

        let held = Lock::wait_keeping_contents(open_at(&path), &path, BRIEF);

        assert!(held.is_ok());
        let kept = std::fs::read_to_string(&target).unwrap();
        assert_eq!(kept, "{\"keep\": true}\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_file_linked_elsewhere_is_refused_and_its_target_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        std::fs::write(&target, "{\"keep\": true}\n").unwrap();
        let path = dir.path().join("x.lock");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let opened = open(&path);

        assert!(opened.is_err());
        let kept = std::fs::read_to_string(&target).unwrap();
        assert_eq!(kept, "{\"keep\": true}\n");
    }

    #[test]
    fn a_hard_linked_lock_file_is_locked_but_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        std::fs::write(&target, "{\"keep\": true}\n").unwrap();
        let path = dir.path().join("x.lock");
        std::fs::hard_link(&target, &path).unwrap();

        let held = Lock::try_take(open_at(&path)).unwrap();

        assert!(held.is_some());
        let kept = std::fs::read_to_string(&target).unwrap();
        assert_eq!(kept, "{\"keep\": true}\n");
    }

    #[test]
    fn a_hard_linked_holder_file_is_left_unwritten() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        std::fs::write(&target, "{\"keep\": true}\n").unwrap();
        let path = dir.path().join("mailbox");
        std::fs::write(&path, "line one\n").unwrap();
        std::fs::hard_link(&target, dir.path().join("mailbox.holder.lock")).unwrap();

        let _held = Lock::wait_keeping_contents(open_at(&path), &path, BRIEF).unwrap();

        let kept = std::fs::read_to_string(&target).unwrap();
        assert_eq!(kept, "{\"keep\": true}\n");
    }

    #[test]
    fn wait_on_a_free_lock_with_no_time_to_spare_takes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        assert!(Lock::wait(open_at(&path), Duration::ZERO).is_ok());
    }

    /// Lines outside a trailing `mod tests` block whose lock may block.
    /// `File::lock` and `lock_shared` are clippy's `disallowed_methods`.
    fn unbounded_locks(text: &str) -> Vec<(usize, &str)> {
        let mut found = vec![];
        let mut depth = 0i32;
        for (n, line) in text.lines().enumerate() {
            if depth == 0 && line.trim_start().starts_with("mod tests {") {
                depth = 1;
                continue;
            }
            if depth > 0 {
                depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
                continue;
            }
            let windows_blocking = line.contains("LOCKFILE_EXCLUSIVE_LOCK")
                && !line.contains("LOCKFILE_FAIL_IMMEDIATELY")
                && !line.trim_start().starts_with("use ")
                && !line.trim_start().starts_with("LOCKFILE_");
            if line.contains("libc::flock") || line.contains("lock_exclusive") || windows_blocking {
                found.push((n + 1, line));
            }
        }
        found
    }

    #[test]
    fn the_check_reads_past_an_early_test_item_and_skips_only_the_tests() {
        let text = "#[cfg(test)]\nmod fakes;\n\nfn take() {\n    unsafe { libc::flock(0, 2) };\n}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        libc::flock(0, 2);\n    }\n}\n\nfn after() { let f = LOCKFILE_EXCLUSIVE_LOCK; }\nfn ok() { let f = LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY; }\n";

        let found: Vec<usize> = unbounded_locks(text).iter().map(|(n, _)| *n).collect();

        assert_eq!(found, [5, 15]);
    }

    /// Every lock in loopherd is tried without blocking, so each wait is
    /// [`Lock::wait`]'s bounded poll.
    #[test]
    fn no_unbounded_lock_wait_remains_in_the_source() {
        let mut found = vec![];
        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (n, line) in unbounded_locks(&text) {
                        found.push(format!("{}:{n}: {line}", path.display()));
                    }
                }
            }
        }
        assert!(found.is_empty(), "unbounded lock:\n{}", found.join("\n"));
    }
}
