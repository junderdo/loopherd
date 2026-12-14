//! Removing a clone on Windows, where an open file or a process working
//! inside it stops the delete until it lets go.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use super::Held;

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
/// holds a file or works inside it, is left whole, failing with [`Held`].
pub(super) fn remove(path: &Path) -> Result<()> {
    stop_fsmonitor(path);
    let aside = aside(path);
    let mut waits = BACKOFF.iter();
    loop {
        match std::fs::rename(path, &aside) {
            Ok(()) => break,
            Err(e) if in_use(&e) => match waits.next() {
                Some(wait) => std::thread::sleep(*wait),
                None => return Err(Held(held(path, &e)).into()),
            },
            Err(e) => return Err(e).with_context(|| format!("remove {}", path.display())),
        }
    }
    let mut waits = BACKOFF.iter();
    loop {
        let Err(e) = std::fs::remove_dir_all(&aside) else {
            return Ok(());
        };
        match waits.next() {
            Some(wait) => std::thread::sleep(*wait),
            None => {
                return Err(e).with_context(|| {
                    format!(
                        "{} was moved to {} to remove, which is left; delete it by hand",
                        path.display(),
                        aside.display()
                    )
                });
            }
        }
    }
}

/// Its daemon works inside the clone; git ignores this where none runs.
fn stop_fsmonitor(path: &Path) {
    let _ = super::clone_git(path, &["fsmonitor--daemon", "stop"]);
}

/// A free name beside `path` to move it to.
fn aside(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".removing-{}", std::process::id()));
    let base = path.with_file_name(name);
    (0..)
        .map(|n| match n {
            0 => base.clone(),
            n => PathBuf::from(format!("{}-{n}", base.display())),
        })
        .find(|candidate| !candidate.exists())
        .expect("an unbounded range runs until a name is free")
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

fn held(path: &Path, e: &std::io::Error) -> String {
    let tries = BACKOFF.len() + 1;
    let files = files_in(path, ASKED_FILES + 1);
    let all_asked = files.len() <= ASKED_FILES;
    let asked = &files[..files.len().min(ASKED_FILES)];
    let who = match restart_manager::holders(asked) {
        Some(holders) if !holders.is_empty() => format!("held by {}", holders.join(", ")),
        Some(_) if all_asked => "no process holds a file in it, so something works inside \
                                 it, such as a shell, an editor or a virus scan"
            .to_string(),
        _ => "Windows didn't say what holds it; close what works in it, such as a shell, an \
              editor or a virus scan"
            .to_string(),
    };
    format!("still in use after {tries} tries ({e}): {who}")
}

/// Up to `cap` files under `dir`, nearest first, following no links.
fn files_in(dir: &Path, cap: usize) -> Vec<PathBuf> {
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
                    format!("{app} (pid {})", info.Process.dwProcessId)
                })
                .collect(),
        )
    }
}
