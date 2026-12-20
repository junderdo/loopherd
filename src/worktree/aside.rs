//! Deleting a folder after moving it aside, so its name is free even when
//! the delete fails.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// A free name beside `path` to move it to.
pub(super) fn free_name(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".removing-{}", std::process::id()));
    let base = path.with_file_name(name);
    (0..)
        .map(|n| match n {
            0 => base.clone(),
            n => PathBuf::from(format!("{}-{n}", base.display())),
        })
        .find(|candidate| candidate.symlink_metadata().is_err())
        .expect("an unbounded range runs until a name is free")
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
                    "warning: {} was moved to {} to remove, which is left ({}); delete it by hand",
                    path.display(),
                    aside.display(),
                    why(&e)
                ));
            }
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
