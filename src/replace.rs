//! Renames over a file other processes may have open, which Windows denies
//! for as long as they do.

use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::{PathPersistError, TempPath};

/// How long a save outlasts "Access is denied", which Windows gives a rename
/// over a file another process is reading or replacing. Elsewhere a denial is
/// final.
pub const REPLACE_DENIED_WAIT: Duration = match cfg!(windows) {
    true => Duration::from_secs(5),
    false => Duration::ZERO,
};

/// Moves `temp` over `path`, outlasting others who have `path` open.
pub fn persist(temp: TempPath, path: &Path) -> Result<(), PathPersistError> {
    let mut unmoved = Some(temp);
    retry_denied(REPLACE_DENIED_WAIT, || {
        let temp = unmoved.take().expect("a failed move gives the file back");
        temp.persist(path).map_err(|e| {
            unmoved = Some(e.path);
            e.error
        })
    })
    .map_err(|error| PathPersistError {
        error,
        path: unmoved.expect("a failed move gives the file back"),
    })
}

/// Runs `attempt` again while it is denied permission, for up to `bound`.
pub fn retry_denied(
    bound: Duration,
    mut attempt: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let started = Instant::now();
    loop {
        match attempt() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && started.elapsed() < bound => {
                thread::sleep(Duration::from_millis(1));
            }
            outcome => return outcome,
        }
    }
}

/// Runs `save` while `path` is held open for reading, let go after a moment,
/// and checks that it outlasted the reader.
#[cfg(all(test, windows))]
pub fn while_briefly_read<T>(path: &Path, save: impl FnOnce() -> T) -> T {
    let held_for = Duration::from_millis(200);
    let reader = std::fs::File::open(path).unwrap();
    let started = Instant::now();
    let saved = thread::scope(|s| {
        s.spawn(move || {
            thread::sleep(held_for);
            drop(reader);
        });
        save()
    });
    assert!(started.elapsed() >= held_for, "{:?}", started.elapsed());
    saved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_denied_attempt_is_retried_until_it_succeeds_or_its_time_is_up_and_others_never() {
        use io::ErrorKind::{NotFound, PermissionDenied};
        let run = |bound: Duration, denials: usize, then: io::Result<()>| {
            let (mut tries, mut then) = (0, Some(then));
            let outcome = retry_denied(bound, || {
                tries += 1;
                match tries > denials {
                    true => then.take().unwrap(),
                    false => Err(PermissionDenied.into()),
                }
            });
            (outcome.map_err(|e| e.kind()), tries)
        };
        let long = Duration::from_secs(60);

        assert_eq!(run(long, 3, Ok(())), (Ok(()), 4));
        assert_eq!(run(long, 0, Err(NotFound.into())), (Err(NotFound), 1));
        assert_eq!(
            run(Duration::ZERO, usize::MAX, Ok(())),
            (Err(PermissionDenied), 1)
        );
        let (outcome, tries) = run(Duration::from_millis(50), usize::MAX, Ok(()));
        assert_eq!(outcome, Err(PermissionDenied));
        assert!(tries > 1, "{tries}");
    }
}
