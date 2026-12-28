//! Deleting a folder after moving it aside, so its name is free even when
//! the delete fails.

use std::path::{Path, PathBuf};
use std::time::Duration;

const REMOVING: &str = ".removing-";

/// A free name beside `path` to move it to.
pub(super) fn free_name(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!("{REMOVING}{}", std::process::id()));
    let base = path.with_file_name(name);
    (0..)
        .map(|n| match n {
            0 => base.clone(),
            n => PathBuf::from(format!("{}-{n}", base.display())),
        })
        .find(|candidate| candidate.symlink_metadata().is_err())
        .expect("an unbounded range runs until a name is free")
}

/// The copies of `path` that earlier removals left under a [`free_name`].
fn copies(path: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return vec![];
    };
    let numbered = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let is_copy = |file: &str| {
        file.strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(REMOVING))
            .is_some_and(|rest| match rest.split_once('-') {
                Some((pid, n)) => numbered(pid) && numbered(n),
                None => numbered(rest),
            })
    };
    let mut copies: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_copy))
        .map(|entry| entry.path())
        .collect();
    copies.sort();
    copies
}

/// Tries once to delete each copy of `path` an earlier removal left. The
/// warnings name those that still won't go.
pub(super) fn sweep(path: &Path) -> Vec<String> {
    copies(path)
        .iter()
        .filter_map(|copy| delete(path, copy, &[], remove, |e| e.to_string()))
        .collect()
}

/// Deletes what's at `copy`, a folder or not, following no link; one already
/// gone is fine.
pub(super) fn remove(copy: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    refused::check()?;
    let kind = match copy.symlink_metadata() {
        Ok(meta) => meta.file_type(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    // Windows deletes a link to a folder, or a junction, only as a folder.
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind) {
        return std::fs::remove_dir(copy);
    }
    match kind.is_dir() {
        true => std::fs::remove_dir_all(copy),
        false => std::fs::remove_file(copy),
    }
}

/// Deletes `aside`, where `path` was moved, trying again after each of
/// `waits`. A copy that won't go is left, and the warning returned names it
/// and `why` the last try failed.
pub(super) fn delete(
    path: &Path,
    aside: &Path,
    waits: &[Duration],
    mut delete: impl FnMut(&Path) -> std::io::Result<()>,
    why: impl FnOnce(&std::io::Error) -> String,
) -> Option<String> {
    let mut waits = waits.iter();
    loop {
        let Err(e) = delete(aside) else {
            return None;
        };
        match waits.next() {
            Some(wait) => std::thread::sleep(*wait),
            None => {
                return Some(format!(
                    "{} was moved to {} to remove, which is left ({}); delete it by hand",
                    crate::private_names::path(path),
                    crate::private_names::path(aside),
                    why(&e)
                ));
            }
        }
    }
}

/// Stands in for a program that holds a copy only once it's moved, which no
/// test can time.
#[cfg(test)]
pub(super) mod refused {
    thread_local! {
        static REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Lets this thread's deletes of moved-aside copies through again when dropped.
    pub struct Refused(());

    /// Fails each delete of a moved-aside copy on this thread.
    pub fn refuse_copy_deletes() -> Refused {
        REFUSED.set(true);
        Refused(())
    }

    impl Drop for Refused {
        fn drop(&mut self) {
            REFUSED.set(false);
        }
    }

    pub fn check() -> std::io::Result<()> {
        match REFUSED.get() {
            true => Err(std::io::Error::other("the test refuses this delete")),
            false => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_that_wont_delete_is_warned_about_by_its_moved_aside_path_and_why() {
        let mut tries = 0;

        let warning = delete(
            Path::new("/w/gate"),
            Path::new("/w/gate.removing-7"),
            &[Duration::ZERO],
            |_| {
                tries += 1;
                Err(std::io::Error::other("directory not empty"))
            },
            |e| format!("{e}; held by git.exe (pid 9)"),
        );

        assert_eq!(tries, 2);
        let warning = warning.unwrap();
        assert!(warning.contains("/w/gate.removing-7"), "{warning}");
        assert!(
            warning.contains("directory not empty; held by git.exe (pid 9)"),
            "{warning}"
        );
    }

    #[test]
    fn a_copy_deleted_on_a_later_try_warns_of_nothing() {
        let mut fails = 1;

        let warning = delete(
            Path::new("/w/gate"),
            Path::new("/w/gate.removing-7"),
            &[Duration::ZERO],
            |_| match fails {
                0 => Ok(()),
                _ => {
                    fails -= 1;
                    Err(std::io::Error::other("in use"))
                }
            },
            |e| e.to_string(),
        );

        assert_eq!(warning, None);
    }

    #[test]
    fn a_copy_already_gone_counts_as_deleted() {
        let dir = tempfile::tempdir().unwrap();

        remove(&dir.path().join("gate.removing-7")).unwrap();
    }

    #[test]
    fn a_link_to_a_folder_is_removed_without_what_it_points_at() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("kept"), "").unwrap();
        let link = dir.path().join("gate.removing-7");
        crate::platform::link_dir(&target, &link).unwrap();

        remove(&link).unwrap();

        assert!(link.symlink_metadata().is_err());
        assert!(target.join("kept").exists());
    }

    #[test]
    fn a_free_name_skips_one_already_taken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate");
        let taken = free_name(&path);
        std::fs::write(&taken, "").unwrap();

        let free = free_name(&path);

        assert_ne!(free, taken);
        assert!(!free.exists());
    }
}
