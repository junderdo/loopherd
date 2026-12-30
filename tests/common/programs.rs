use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// What `scripts/install` and its extras run from `PATH`. A test's own stubs
/// (`cargo`, `claude`, `herdr`, `curl`) and what the scripts do without
/// (`timeout`, `setsid`, `git`, `ps`, a checksum tool) aren't here.
#[allow(dead_code)]
pub const INSTALL_NEEDS: &[&str] = &[
    "awk", "bash", "cat", "chmod", "cmp", "cp", "cut", "date", "dirname", "env", "find", "grep",
    "head", "jq", "mkdir", "mktemp", "mv", "rm", "sed", "sh", "sort", "tail", "tr", "true",
    "uname",
];

/// Where a test takes real programs from: the system's dirs, then `path`.
/// The system's come first because a program on `path` can be a stand-in that
/// runs the next one of its name on `PATH`, as Claude Code's `rm` does, and a
/// dir holding one link per name has no next one.
pub fn search_dirs(path: &OsStr) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec!["/usr/bin".into(), "/bin".into()];
    dirs.extend(std::env::split_paths(path));
    dirs
}

/// `name` in the first of `dirs` that has it.
#[allow(dead_code)]
pub fn program_in(dirs: &[PathBuf], name: &str) -> PathBuf {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("no {name} in {dirs:?}"))
}

/// Fills `bin` with a link to each program in `dirs` but `hidden`, the first
/// of a name winning, and returns it as a `PATH`. Panics, naming the program,
/// when one of `needed` isn't there.
#[allow(dead_code)]
pub fn link_all_but(bin: &Path, hidden: &str, dirs: &[PathBuf], needed: &[&str]) -> String {
    fs::create_dir_all(bin).unwrap();
    for dir in dirs {
        // PATH may name dirs that don't exist or can't be read; `needed` catches one that matters.
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
            let (program, link) = (entry.path(), bin.join(entry.file_name()));
            if entry.file_name() != hidden
                && program.is_file()
                && fs::symlink_metadata(&link).is_err()
            {
                symlink(&program, &link)
                    .unwrap_or_else(|e| panic!("linking {}: {e}", program.display()));
            }
        }
    }
    for name in needed.iter().filter(|name| **name != hidden) {
        assert!(
            bin.join(name).is_file(),
            "no {name} in {}, linked from {dirs:?}",
            bin.display()
        );
    }
    bin.display().to_string()
}
