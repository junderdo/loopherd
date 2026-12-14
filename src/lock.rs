//! Exclusive flocks that release the moment their guard drops.

use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// How long to wait for a lock held only for a read and rewrite.
pub const BRIEF: Duration = Duration::from_secs(30);

/// The longest pause between tries in [`Lock::wait`].
const MAX_POLL: Duration = Duration::from_millis(50);

/// An exclusive flock on a file, released when dropped.
#[derive(Debug)]
pub struct Lock(File);

impl Lock {
    /// Waits up to `bound` for `file`'s lock. Gives up with a `TimedOut`
    /// error naming the holder's PID where the system lists it, since any
    /// process that can open the file, read-only included, can hold it.
    pub fn wait(file: File, bound: Duration) -> io::Result<Lock> {
        let given_up = Instant::now() + bound;
        let mut pause = Duration::from_millis(1);
        loop {
            if try_flock(&file)? {
                return Ok(Lock(file));
            }
            let now = Instant::now();
            if now >= given_up {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "held past {}{}",
                        humantime::format_duration(bound),
                        held_by(&file, read_proc_locks)
                    ),
                ));
            }
            std::thread::sleep(pause.min(given_up - now));
            pause = (pause * 2).min(MAX_POLL);
        }
    }

    /// Locks `file`, or returns `None` at once if another holder has it.
    pub fn try_take(file: File) -> io::Result<Option<Lock>> {
        Ok(try_flock(&file)?.then_some(Lock(file)))
    }

    /// The locked file, still locked: whoever holds it, or a process it is
    /// passed to, keeps the lock until every copy closes.
    #[cfg(unix)]
    pub fn into_file(self) -> File {
        let lock = std::mem::ManuallyDrop::new(self);
        // SAFETY: `lock` is never dropped, so the file is read out exactly once.
        unsafe { std::ptr::read(&lock.0) }
    }
}

#[cfg(unix)]
impl Drop for Lock {
    fn drop(&mut self) {
        // Unlock before close: a child forked by another thread shares this open
        // file description until it execs, and closing alone leaves it locked.
        let _ = flock(&self.0, libc::LOCK_UN);
    }
}

#[cfg(unix)]
fn try_flock(file: &File) -> io::Result<bool> {
    match flock(file, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The most times [`held_by`] reads `/proc/locks` looking for two listings in
/// a row that match, since a listing past a page isn't one snapshot.
#[cfg(target_os = "linux")]
const PROC_LOCKS_READS: usize = 5;

/// `; held by …` naming the process holding `file`'s lock, where the system lists it.
pub fn holder(file: &File) -> String {
    held_by(file, read_proc_locks)
}

#[cfg(windows)]
fn try_flock(_: &File) -> io::Result<bool> {
    Err(crate::platform::unsupported("locking a file"))
}

fn read_proc_locks() -> io::Result<String> {
    read_listing(File::open("/proc/locks")?)
}

/// A seq_file listing in reads of a page or more. Each `read()` restarts the
/// listing by position, so small reads (as `read_to_string`'s first ones are)
/// skip a line when a lock ahead of it drops between them; one read returns up
/// to a page as a consistent snapshot.
fn read_listing(mut source: impl io::Read) -> io::Result<String> {
    let mut listing = vec![];
    let mut chunk = vec![0; 64 * 1024];
    loop {
        match source.read(&mut chunk)? {
            0 => break,
            n => listing.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8(listing).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(target_os = "linux")]
fn held_by(file: &File, proc_locks: impl FnMut() -> io::Result<String>) -> String {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = file.metadata() else {
        return "; holder unknown".to_string();
    };
    named(agreed_holders(proc_locks, &lock_id(&meta)), meta.ino())
}

/// The pids holding a flock on `path`, as this process's pid namespace numbers them.
#[cfg(target_os = "linux")]
pub fn flock_holders(path: &std::path::Path) -> io::Result<Vec<u32>> {
    agreed_holders(read_proc_locks, &lock_id(&std::fs::metadata(path)?))
}

/// The file as `/proc/locks` names it: `<major>:<minor>:<inode>`.
#[cfg(target_os = "linux")]
fn lock_id(meta: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let dev = meta.dev();
    format!(
        "{:02x}:{:02x}:{}",
        libc::major(dev),
        libc::minor(dev),
        meta.ino()
    )
}

/// The holders of `id` in the first two listings in a row that match byte for
/// byte, or every pid any listing named when none match within
/// [`PROC_LOCKS_READS`]. Two matching listings can't have both skipped a line
/// unless the same drop repeats at the same place.
#[cfg(target_os = "linux")]
fn agreed_holders(mut read: impl FnMut() -> io::Result<String>, id: &str) -> io::Result<Vec<u32>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut last: Option<String> = None;
    for _ in 0..PROC_LOCKS_READS {
        let listing = read()?;
        if last.as_ref() == Some(&listing) {
            return Ok(holders(&listing, id));
        }
        seen.extend(holders(&listing, id));
        last = Some(listing);
    }
    Ok(seen.into_iter().collect())
}

#[cfg(not(target_os = "linux"))]
fn held_by(_: &File, _: impl FnMut() -> io::Result<String>) -> String {
    "; holder unknown".to_string()
}

/// The pids `/proc/locks` text lists holding a flock on `id`, `<major>:<minor>:<inode>`,
/// sorted and each once: a lock added between reads can repeat a line.
#[cfg(target_os = "linux")]
fn holders(locks: &str, id: &str) -> Vec<u32> {
    // A blocked waiter's line carries "->"; it doesn't hold the lock.
    let pids: std::collections::BTreeSet<u32> = locks
        .lines()
        .filter(|line| !line.contains("->"))
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            match fields[..] {
                [_, "FLOCK", _, _, pid, at, ..] if at == id => pid.parse().ok(),
                _ => None,
            }
        })
        .collect();
    pids.into_iter().collect()
}

/// How the timeout names the holders: their pids, or why there are none. The
/// list can be empty because the holder let go after the failed try, or because
/// `/proc/locks` always hides holders in another pid namespace.
#[cfg(target_os = "linux")]
fn named(listed: io::Result<Vec<u32>>, inode: u64) -> String {
    match listed {
        Ok(pids) if pids.is_empty() => {
            format!("; holder not found in /proc/locks for inode {inode}")
        }
        Ok(pids) => {
            let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
            format!(" by pid {}", pids.join(", "))
        }
        Err(e) => format!("; holder unknown, can't read /proc/locks: {e}"),
    }
}

#[cfg(unix)]
fn flock(file: &File, op: libc::c_int) -> io::Result<()> {
    // SAFETY: flock on a descriptor `file` keeps open for the call.
    match unsafe { libc::flock(file.as_raw_fd(), op) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

impl Deref for Lock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl DerefMut for Lock {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn flock_holders_names_this_process_holding_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.lock");
        let _held = Lock::try_take(File::create(&path).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(flock_holders(&path).unwrap(), [std::process::id()]);
    }
    use std::path::Path;

    fn open(path: &Path) -> File {
        File::create(path).unwrap()
    }

    #[test]
    fn a_held_lock_refuses_a_try_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = Lock::try_take(open(&path)).unwrap().unwrap();
        assert!(Lock::try_take(open(&path)).unwrap().is_none());
        drop(first);
        assert!(Lock::try_take(open(&path)).unwrap().is_some());
    }

    #[test]
    fn wait_blocks_until_the_holder_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = Lock::wait(open(&path), BRIEF).unwrap();
        let waiter = {
            let path = path.clone();
            std::thread::spawn(move || Lock::wait(open(&path), BRIEF).unwrap())
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!waiter.is_finished());
        drop(first);
        waiter.join().unwrap();
    }

    #[test]
    fn dropping_frees_it_while_a_spawning_thread_holds_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = Lock::wait(open(&path), BRIEF).unwrap();
        // A child forked by another thread holds this copy until it execs.
        let _inherited = first.try_clone().unwrap();
        drop(first);
        assert!(Lock::try_take(open(&path)).unwrap().is_some());
    }

    #[test]
    fn wait_gives_up_after_its_bound_and_names_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let _held = Lock::try_take(open(&path)).unwrap().unwrap();

        let started = std::time::Instant::now();
        let e = Lock::wait(open(&path), Duration::from_millis(100)).unwrap_err();

        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let holder = format!("by pid {}", std::process::id());
        if cfg!(target_os = "linux") {
            assert!(e.to_string().contains(&holder), "{e}");
        }
        assert!(e.to_string().starts_with("held past 100ms"), "{e}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_files_holder_is_looked_up_by_its_device_and_inode() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir.path().join("x.lock"));
        let meta = file.metadata().unwrap();
        let (dev, ino) = (meta.dev(), meta.ino());
        let id = format!("{:02x}:{:02x}:{ino}", libc::major(dev), libc::minor(dev));
        let listing = format!("1: FLOCK  ADVISORY  WRITE 4242 {id} 0 EOF\n");

        let found = held_by(&file, || Ok(listing.clone()));
        let missing = held_by(&file, || Ok(String::new()));

        assert_eq!(found, " by pid 4242");
        assert_eq!(
            missing,
            format!("; holder not found in /proc/locks for inode {ino}")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_skipped_by_one_read_of_proc_locks_is_found_on_the_next() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir.path().join("x.lock"));
        let meta = file.metadata().unwrap();
        let (dev, ino) = (meta.dev(), meta.ino());
        let id = format!("{:02x}:{:02x}:{ino}", libc::major(dev), libc::minor(dev));
        let held = format!("1: FLOCK  ADVISORY  WRITE 4242 {id} 0 EOF\n");

        let found = held_by(&file, serve(vec![String::new(), held]));

        assert_eq!(found, " by pid 4242");
    }

    /// Serves `reads` in order, then repeats the last, as a listing that settles.
    fn serve(reads: Vec<String>) -> impl FnMut() -> io::Result<String> {
        let mut reads = reads.into_iter();
        let mut last = String::new();
        move || {
            if let Some(read) = reads.next() {
                last = read;
            }
            Ok(last.clone())
        }
    }

    /// A `/proc/locks` listing: a lock on an unrelated inode for each of
    /// `others`, then a flock on 08:20:77 by each of `holders`.
    fn listing(others: &[u32], holders: &[u32]) -> String {
        let others = others
            .iter()
            .map(|pid| format!("1: POSIX  ADVISORY  WRITE {pid} 08:20:1 0 EOF\n"));
        let holders = holders
            .iter()
            .map(|pid| format!("2: FLOCK  ADVISORY  WRITE {pid} 08:20:77 0 EOF\n"));
        others.chain(holders).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_seen_once_is_named_though_later_reads_skip_it() {
        let reads = vec![
            listing(&[1], &[7]),
            listing(&[2], &[]),
            listing(&[3], &[]),
            listing(&[4], &[]),
            listing(&[5], &[]),
        ];

        let agreed = agreed_holders(serve(reads), "08:20:77");

        assert_eq!(agreed.unwrap(), [7]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_skipped_by_two_reads_is_named_once_the_listing_settles() {
        let reads = vec![listing(&[1], &[]), listing(&[2], &[]), listing(&[3], &[7])];

        let agreed = agreed_holders(serve(reads), "08:20:77");

        assert_eq!(agreed.unwrap(), [7]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn two_matching_listings_without_the_holder_say_it_let_go() {
        let reads = vec![listing(&[1], &[7]), listing(&[1], &[]), listing(&[1], &[])];

        let agreed = agreed_holders(serve(reads), "08:20:77");

        assert_eq!(agreed.unwrap(), Vec::<u32>::new());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listings_that_never_match_name_every_pid_any_of_them_listed() {
        let reads = vec![
            listing(&[1], &[]),
            listing(&[2], &[8]),
            listing(&[3], &[]),
            listing(&[4], &[7]),
            listing(&[5], &[]),
        ];

        let agreed = agreed_holders(serve(reads), "08:20:77");

        assert_eq!(agreed.unwrap(), [7, 8]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listings_that_never_match_stop_at_the_read_cap_with_their_union() {
        let mut made = 0;
        let read = || {
            made += 1;
            Ok(listing(&[made], &[100 + made]))
        };

        let agreed = agreed_holders(read, "08:20:77");

        assert_eq!(agreed.unwrap(), [101, 102, 103, 104, 105]);
        assert_eq!(made as usize, PROC_LOCKS_READS);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_listed_twice_is_named_once() {
        let locks = "1: FLOCK  ADVISORY  WRITE 7 08:20:77 0 EOF\n\
                     1: FLOCK  ADVISORY  WRITE 7 08:20:77 0 EOF\n";

        let named = named(Ok(holders(locks, "08:20:77")), 77);

        assert_eq!(named, " by pid 7");
    }

    /// Serves `chunks` one per `read()`, recording each buffer's length.
    struct Chunked {
        chunks: std::vec::IntoIter<&'static str>,
        asked: Vec<usize>,
    }

    impl io::Read for Chunked {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.asked.push(buf.len());
            let chunk = self.chunks.next().unwrap_or("").as_bytes();
            buf[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn the_listing_is_read_whole_a_page_or_more_at_a_time() {
        let mut source = Chunked {
            chunks: vec!["1: FLOCK a\n", "2: FLOCK b\n"].into_iter(),
            asked: vec![],
        };

        let listing = read_listing(&mut source).unwrap();

        assert_eq!(listing, "1: FLOCK a\n2: FLOCK b\n");
        assert_eq!(source.asked.len(), 3);
        assert!(
            source.asked.iter().all(|&n| n >= 4096),
            "{:?}",
            source.asked
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_listing_shows_a_lock_this_process_holds() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let held = Lock::try_take(open(&dir.path().join("x.lock")))
            .unwrap()
            .unwrap();
        let ino = held.metadata().unwrap().ino();

        let listing = read_proc_locks().unwrap();

        let pid = std::process::id().to_string();
        assert!(
            listing
                .lines()
                .any(|line| line.contains(&format!(":{ino} "))
                    && line.split_whitespace().any(|f| f == pid)),
            "{listing}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_missing_from_proc_locks_is_said_with_the_inode() {
        let locks = "1: FLOCK  ADVISORY  WRITE 4242 08:20:77 0 EOF\n";

        let named = named(Ok(holders(locks, "08:20:99")), 99);

        assert_eq!(named, "; holder not found in /proc/locks for inode 99");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_listed_in_proc_locks_is_named_and_a_waiter_isnt() {
        let locks = "1: FLOCK  ADVISORY  WRITE 4242 08:20:77 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 5151 08:20:77 0 EOF\n";

        let named = named(Ok(holders(locks, "08:20:77")), 77);

        assert_eq!(named, " by pid 4242");
    }

    #[test]
    fn wait_on_a_free_lock_with_no_time_to_spare_takes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        assert!(Lock::wait(open(&path), Duration::ZERO).is_ok());
    }

    /// Lines outside a trailing `mod tests` block whose flock may block.
    /// `File::lock` and `lock_shared` are clippy's `disallowed_methods`.
    fn unbounded_flocks(text: &str) -> Vec<(usize, &str)> {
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
            let flock = line.contains("LOCK_EX") || line.contains("LOCK_SH");
            if (flock && !line.contains("LOCK_NB")) || line.contains("lock_exclusive") {
                found.push((n + 1, line));
            }
        }
        found
    }

    #[test]
    fn the_check_reads_past_an_early_test_item_and_skips_only_the_tests() {
        let text = "#[cfg(test)]\nmod fakes;\n\nfn take() {\n    unsafe { libc::flock(0, libc::LOCK_EX) };\n}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        libc::LOCK_EX;\n    }\n}\n\nfn after() { libc::LOCK_SH; }\n";

        let found: Vec<usize> = unbounded_flocks(text).iter().map(|(n, _)| *n).collect();

        assert_eq!(found, [5, 15]);
    }

    /// Every flock in loopherd is non-blocking, so each wait is [`Lock::wait`]'s bounded poll.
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
                    for (n, line) in unbounded_flocks(&text) {
                        found.push(format!("{}:{n}: {line}", path.display()));
                    }
                }
            }
        }
        assert!(found.is_empty(), "unbounded flock:\n{}", found.join("\n"));
    }
}
