//! Hides the human's live herdr from a test binary before any of its tests
//! runs, however the binary was started (docs/decisions/D286.md). Every test
//! binary declares `mod no_herdr;`, which is all it takes;
//! `tests/herdr_hidden.rs` fails naming a test file that doesn't.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Set once the environment is clean, so a binary a test starts again as its
/// own child keeps the fake herdr that test gave it.
pub const HIDDEN: &str = "LOOPHERD_TEST_HERDR_HIDDEN";

/// Runs before `main`, while the process has one thread.
#[used]
#[cfg_attr(
    all(unix, not(target_vendor = "apple")),
    unsafe(link_section = ".init_array")
)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(windows, unsafe(link_section = ".CRT$XCU"))]
static BEFORE_MAIN: extern "C" fn() = hide;

extern "C" fn hide() {
    if std::env::var_os(HIDDEN).is_some() {
        return;
    }
    // Even a live run reaches herdr through PATH, never a pane's own binary.
    set("HERDR_BIN_PATH", OsStr::new(""));
    let live = matches!(env!("CARGO_CRATE_NAME"), "live" | "windows_live")
        && std::env::var_os("LOOPHERD_LIVE").is_some_and(|on| on == "1");
    if live {
        return;
    }
    // Tests put these on the PATHs they build, so a herdr here can't be hidden.
    for dir in ["/usr/bin", "/bin"] {
        if cfg!(unix) && holds_herdr(Path::new(dir)) {
            eprintln!(
                "loopherd's tests won't run with a herdr in {dir}: they put {dir} on PATH \
                 themselves, so they could reach your live herdr. Move it to another directory."
            );
            std::process::exit(1);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        set("PATH", &without_herdr(&path));
    }
    for var in ["HERDR_SOCKET_PATH", "HERDR_SESSION"] {
        // SAFETY: see `set`.
        unsafe { std::env::remove_var(var) };
    }
    set(HIDDEN, OsStr::new("1"));
}

fn set(var: &str, value: &OsStr) {
    // SAFETY: called only from `hide`, before `main` and so before any thread.
    unsafe { std::env::set_var(var, value) };
}

/// `path` with each directory that holds a herdr replaced by one that links to
/// everything else in it, or left out where that can't be made.
fn without_herdr(path: &OsStr) -> OsString {
    let dirs = std::env::split_paths(path).filter_map(|dir| match holds_herdr(&dir) {
        true => links_to_the_rest(&dir),
        false => Some(dir),
    });
    std::env::join_paths(dirs).expect("directories split from a PATH join again")
}

fn holds_herdr(dir: &Path) -> bool {
    let names: &[&str] = match cfg!(windows) {
        true => &["herdr.exe", "herdr.com", "herdr.cmd", "herdr.bat", "herdr"],
        false => &["herdr"],
    };
    names.iter().any(|name| dir.join(name).is_file())
}

/// Kept beside the test binary, in `target`, for the next one to reuse.
#[cfg(unix)]
fn links_to_the_rest(dir: &Path) -> Option<PathBuf> {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let dir = dir.canonicalize().ok()?;
    let mut key = DefaultHasher::new();
    (&dir, dir.metadata().ok()?.modified().ok()?).hash(&mut key);
    let root = std::env::current_exe().ok()?.parent()?.join("no-herdr");
    let links = root.join(format!("{:016x}", key.finish()));
    if links.is_dir() {
        return Some(links);
    }
    // Renamed into place whole: other test binaries start at the same time.
    let partial = root.join(format!("partial-{}", std::process::id()));
    std::fs::create_dir_all(&partial).ok()?;
    for entry in dir.read_dir().ok()?.flatten() {
        if entry.file_name() != "herdr" {
            std::os::unix::fs::symlink(entry.path(), partial.join(entry.file_name())).ok()?;
        }
    }
    if std::fs::rename(&partial, &links).is_err() {
        let _ = std::fs::remove_dir_all(&partial);
    }
    links.is_dir().then_some(links)
}

/// Removes the links made for a stand-in's temp directory, which nothing reuses.
#[cfg(unix)]
#[allow(dead_code)] // only the tests of this module start with a stand-in
pub fn remove_links<'a>(path: impl Iterator<Item = &'a str>) {
    for dir in path.map(Path::new) {
        if dir.parent().is_some_and(|root| root.ends_with("no-herdr")) {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

/// Windows needs a privilege to make symlinks.
#[cfg(not(unix))]
fn links_to_the_rest(_: &Path) -> Option<PathBuf> {
    None
}
