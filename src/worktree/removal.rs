//! Removing a clone on Windows, where an open file or a process working
//! inside it stops the delete until it lets go.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use super::held::{is_sharing_violation, named_holders};
use super::{Held, aside};

/// The waits between tries, while what holds a clone lets go.
const BACKOFF: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
];

/// The most files of a held clone asked about, so a large one stays quick.
const ASKED_FILES: usize = 4096;

/// Stops the clone's fsmonitor daemon, then moves the clone aside and
/// deletes it. A clone that can't be moved, as Windows refuses while anything
/// holds a file or works inside it, is left whole, failing with [`Held`]; a
/// moved copy `delete` can't delete is returned as a warning, as `path` is free.
pub(super) fn remove(
    path: &Path,
    delete: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<Option<String>> {
    stop_fsmonitor(path);
    let moved = aside::free_name(path);
    let mut waits = BACKOFF.iter();
    loop {
        match std::fs::rename(path, &moved) {
            Ok(()) => break,
            Err(e) if is_denied(&e) && !can_make(&moved) => {
                return Err(Held(unwritable_root(path, &e)).into());
            }
            Err(e) if in_use(&e) => match waits.next() {
                Some(wait) => std::thread::sleep(*wait),
                None => return Err(Held(held(path, &e)).into()),
            },
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("remove {}", crate::private_names::path(path)));
            }
        }
    }
    Ok(aside::delete(path, &moved, &BACKOFF, delete, |e| {
        held(&moved, e)
    }))
}

/// Its daemon works inside the clone; git ignores this where none runs. The
/// daemon's pipe is named for the clone's own git dir, but git reads its config
/// from an empty common dir, never the clone's, which its member can write.
fn stop_fsmonitor(path: &Path) {
    let Ok(common) = tempfile::tempdir() else {
        return;
    };
    for dir in ["objects", "refs"] {
        if std::fs::create_dir(common.path().join(dir)).is_err() {
            return;
        }
    }
    let args = ["fsmonitor--daemon", "stop"];
    let mut command = super::plain_git(path);
    command
        .env("GIT_DIR", path.join(".git"))
        .env("GIT_COMMON_DIR", common.path())
        .env("GIT_WORK_TREE", path)
        .args(args);
    let _ = super::output(command, &args);
}

fn is_denied(e: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
}

/// Whether a folder can be made at `aside`, as moving the clone there needs.
fn can_make(aside: &Path) -> bool {
    let made = std::fs::create_dir(aside).is_ok();
    if made {
        let _ = std::fs::remove_dir(aside);
    }
    made
}

fn unwritable_root(path: &Path, e: &std::io::Error) -> String {
    let root = path.parent().unwrap_or(path);
    format!(
        "{e}: no folder can be made in {} to move the clone aside before deleting it",
        crate::private_names::path(root)
    )
}

fn in_use(e: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };
    e.raw_os_error().is_some_and(|code| {
        [
            ERROR_ACCESS_DENIED,
            ERROR_SHARING_VIOLATION,
            ERROR_LOCK_VIOLATION,
        ]
        .contains(&(code as u32))
    })
}

/// What holds the clone at `path`, as Windows tells it.
fn held(path: &Path, e: &std::io::Error) -> String {
    let files = files_in(path, ASKED_FILES + 1);
    let all_asked = files.len() <= ASKED_FILES;
    let asked = &files[..files.len().min(ASKED_FILES)];
    let file_holders = restart_manager::holders(asked);
    let working = crate::process::working_in(path);
    holders_message(e, file_holders, all_asked, &working)
}

/// Names processes holding its files, then processes working inside it,
/// else what went unasked: `file_holders` is `None` where Restart Manager
/// couldn't say, and `all_asked` is false when only some files were asked.
fn holders_message(
    e: &std::io::Error,
    file_holders: Option<Vec<String>>,
    all_asked: bool,
    working: &crate::process::WorkingIn,
) -> String {
    let tries = BACKOFF.len() + 1;
    let named: Vec<String> = file_holders
        .iter()
        .flatten()
        .map(|holder| format!("{holder} holds a file in it"))
        .chain(working.named.iter().map(|p| format!("{p} works inside it")))
        .collect();
    if !named.is_empty() {
        return named_holders(e, &named, tries);
    }
    let mut unasked = vec![];
    if file_holders.is_none() || !all_asked {
        unasked.push("which processes hold its files".to_string());
    }
    if working.unread > 0 {
        let processes = match working.unread {
            1 => "1 process works".to_string(),
            n => format!("{n} processes work"),
        };
        unasked.push(format!("where {processes}, such as one run elevated"));
    }
    let who = if unasked.is_empty() {
        "no process holds a file in it or works inside it; close what may scan it, such \
         as a virus scan or an indexer"
            .to_string()
    } else {
        format!(
            "Windows didn't say {}; close what may use it, such as a shell, an editor or a \
             virus scan",
            unasked.join(", or ")
        )
    };
    // Windows answers a move of a folder something holds with access denied
    // too, so only a sharing violation says by itself that it's in use.
    if is_sharing_violation(e) {
        format!("still in use after {tries} tries ({e}): {who}")
    } else {
        format!("{e}, after {tries} tries: {who}")
    }
}

/// Up to `cap` files under `dir`, nearest first, following no links; `dir`
/// itself when it's a file.
fn files_in(dir: &Path, cap: usize) -> Vec<PathBuf> {
    if dir.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return vec![dir.to_path_buf()];
    }
    let mut files = vec![];
    let mut dirs = std::collections::VecDeque::from([dir.to_path_buf()]);
    while let Some(dir) = dirs.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push_back(entry.path()),
                Ok(kind) if kind.is_file() => files.push(entry.path()),
                _ => {}
            }
            if files.len() >= cap {
                return files;
            }
        }
    }
    files
}

mod restart_manager {
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::RestartManager::{
        CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
        RmStartSession,
    };

    struct Session(u32);

    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: the session was started by `holders` and is ended once.
            unsafe { RmEndSession(self.0) };
        }
    }

    /// Each process holding one of `files`, as `<app> (pid <n>)`; `None`
    /// when Restart Manager can't be asked.
    pub fn holders(files: &[PathBuf]) -> Option<Vec<String>> {
        if files.is_empty() {
            return Some(vec![]);
        }
        let mut handle = 0;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        // SAFETY: `key` holds the CCH_RM_SESSION_KEY + 1 units the call writes.
        if unsafe { RmStartSession(&mut handle, 0, key.as_mut_ptr()) } != ERROR_SUCCESS {
            return None;
        }
        let session = Session(handle);
        let wide: Vec<Vec<u16>> = files
            .iter()
            .map(|f| f.as_os_str().encode_wide().chain([0]).collect())
            .collect();
        let names: Vec<*const u16> = wide.iter().map(|w| w.as_ptr()).collect();
        // SAFETY: `names` points at NUL-terminated paths that outlive the call.
        let registered = unsafe {
            RmRegisterResources(
                session.0,
                names.len() as u32,
                names.as_ptr(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
            )
        };
        if registered != ERROR_SUCCESS {
            return None;
        }
        let mut infos: Vec<RM_PROCESS_INFO> = vec![];
        loop {
            let (mut needed, mut count, mut reasons) = (0u32, infos.len() as u32, 0u32);
            // SAFETY: `infos` holds `count` entries for the call to fill.
            let status = unsafe {
                RmGetList(
                    session.0,
                    &mut needed,
                    &mut count,
                    infos.as_mut_ptr(),
                    &mut reasons,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    infos.truncate(count as usize);
                    break;
                }
                // SAFETY: RM_PROCESS_INFO is plain data, valid all zeroes.
                ERROR_MORE_DATA => infos.resize(needed as usize, unsafe { std::mem::zeroed() }),
                _ => return None,
            }
        }
        Some(
            infos
                .iter()
                .map(|info| {
                    let name = &info.strAppName;
                    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                    let app = String::from_utf16_lossy(&name[..len]);
                    let app = crate::private_names::quoted(&app);
                    format!("{app} (pid {})", info.Process.dwProcessId)
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::WorkingIn;

    fn sharing_violation() -> std::io::Error {
        let code = windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        std::io::Error::from_raw_os_error(code as i32)
    }

    #[test]
    fn unread_processes_say_windows_didnt_say_where_they_work() {
        let working = WorkingIn {
            named: vec![],
            unread: 3,
        };

        let message = holders_message(&sharing_violation(), Some(vec![]), true, &working);

        assert!(
            message.contains("where 3 processes work, such as one run elevated"),
            "{message}"
        );
        assert!(
            !message.contains("no process holds a file in it"),
            "{message}"
        );
    }

    fn siblings(path: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn a_moved_copy_that_wont_delete_is_a_warning_naming_it_not_a_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gate");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("file"), "").unwrap();
        let mut tries = 0;

        let left = remove(&path, |_| {
            tries += 1;
            let code = windows_sys::Win32::Foundation::ERROR_DIR_NOT_EMPTY;
            Err(std::io::Error::from_raw_os_error(code as i32))
        });

        let warning = left.unwrap().unwrap();
        assert_eq!(tries, BACKOFF.len() + 1);
        assert!(!path.exists());
        let copies = siblings(&path);
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(copies[0].join("file").exists());
        let moved = format!("{} was moved to {}", path.display(), copies[0].display());
        assert!(warning.starts_with(&moved), "{warning}");
    }

    #[test]
    fn a_plain_file_is_removed_on_the_first_try() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gate");
        std::fs::write(&path, "stray").unwrap();
        let mut tries = 0;

        let left = remove(&path, |copy| {
            tries += 1;
            aside::remove(copy)
        });

        assert_eq!(left.unwrap(), None);
        assert_eq!(tries, 1);
        assert_eq!(siblings(&path), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_held_plain_file_names_the_process_holding_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gate");
        std::fs::write(&path, "stray").unwrap();
        // Shares reading alone, so nothing can move or delete it.
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();

        let err = remove(&path, aside::remove).unwrap_err();

        let pid = format!(" (pid {})", std::process::id());
        let err = format!("{err:#}");
        assert!(err.contains(&pid), "{err}");
        assert!(path.exists());

        // A private herd called what Windows calls this process.
        let (named, _) = err.split_once(&pid).unwrap();
        let in_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        let word = named.trim_end_matches(".exe");
        let herd = &word[word.rfind(|c| !in_name(c)).map_or(0, |at| at + 1)..];
        assert!(!herd.is_empty(), "{err}");
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), herd, "bobby", "");
        let cut = crate::private_names::answering(&answer, || remove(&path, aside::remove));
        let cut = format!("{:#}", cut.unwrap_err());
        let whole = format!("{herd}{}{pid}", &named[word.len()..]);
        assert!(err.contains(&whole), "{err}");
        assert!(cut.contains(&whole.replacen(herd, "[private]", 1)), "{cut}");
        assert!(!cut.contains(&whole), "{cut}");
    }

    #[test]
    fn an_answer_cuts_a_private_folder_no_clone_can_be_moved_in() {
        let root = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let denied = std::io::Error::from_raw_os_error(5);

        let said = crate::private_names::answering(&answer, || {
            unwritable_root(&root.path().join("topsecret/pr"), &denied)
        });

        assert!(said.contains("[private] to move the clone aside"), "{said}");
        assert!(!said.contains("topsecret"), "{said}");
    }

    #[test]
    fn windows_sharing_and_lock_violations_count_as_sharing_violations() {
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        for code in [ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION] {
            let e = std::io::Error::from_raw_os_error(code as i32);
            assert!(is_sharing_violation(&e), "{code}");
        }
    }

    #[test]
    fn with_every_process_read_no_process_holds_it() {
        let working = WorkingIn::default();

        let message = holders_message(&sharing_violation(), Some(vec![]), true, &working);

        assert!(
            message.contains("no process holds a file in it"),
            "{message}"
        );
    }
}
