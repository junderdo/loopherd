//! Each herd's gate runs, appended one JSON line per run to
//! `gates/<herd>.jsonl` under the state dir, for `stats` to read.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::lock::Lock;

/// The live file moves aside to `<herd>.1.jsonl` past this, replacing the one
/// there, so a herd keeps at most two files' worth of runs.
const ROTATE_AT: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRun {
    /// The member whose branch on origin pointed at `head`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    pub head: String,
    /// As `origin/<branch>`.
    pub base: String,
    pub base_sha: String,
    /// RFC 3339, UTC, as are `started` and `ended`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<String>,
    pub started: String,
    pub ended: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    Fail,
    /// Written by a later version.
    #[serde(other)]
    Unknown,
}

pub fn record(state_dir: &Path, herd: &str, run: &GateRun) -> Result<()> {
    let path = live(state_dir, herd);
    let dir = state_dir.join("gates");
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let lock_path = lock(state_dir, herd);
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    // Two brokers can gate in one herd; unlocked, one's rotation renames the
    // other's fresh live file over the rotated runs.
    let _held = Lock::wait(lock_file, crate::lock::BRIEF)
        .with_context(|| format!("lock {}", lock_path.display()))?;
    if fs::metadata(&path).is_ok_and(|m| m.len() >= ROTATE_AT) {
        fs::rename(&path, rotated(state_dir, herd))
            .with_context(|| format!("rotate {}", path.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let mut line = if ends_torn(&mut file)? {
        vec![b'\n']
    } else {
        vec![]
    };
    serde_json::to_writer(&mut line, run)?;
    line.push(b'\n');
    file.write_all(&line)
        .with_context(|| format!("append to {}", path.display()))
}

/// Whether `file` ends partway through a line, as a short write leaves it.
fn ends_torn(file: &mut File) -> Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    let mut last = [0];
    file.seek(SeekFrom::End(-1))?;
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// `herd`'s runs, oldest first, and a warning for each line or file that
/// couldn't be read. A herd that never gated has none.
pub fn read(state_dir: &Path, herd: &str) -> (Vec<GateRun>, Vec<String>) {
    let mut runs = vec![];
    let mut warnings = vec![];
    for path in [rotated(state_dir, herd), live(state_dir, herd)] {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warnings.push(format!("read {}: {e}", path.display()));
                continue;
            }
        };
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(line) {
                Ok(run) => runs.push(run),
                Err(e) => warnings.push(format!("{}:{}: {e}", path.display(), i + 1)),
            }
        }
    }
    (runs, warnings)
}

/// Every file `herd`'s record keeps, for `herd remove` to delete.
pub fn files(state_dir: &Path, herd: &str) -> [PathBuf; 3] {
    [
        rotated(state_dir, herd),
        live(state_dir, herd),
        lock(state_dir, herd),
    ]
}

fn live(state_dir: &Path, herd: &str) -> PathBuf {
    state_dir.join("gates").join(format!("{herd}.jsonl"))
}

fn rotated(state_dir: &Path, herd: &str) -> PathBuf {
    state_dir.join("gates").join(format!("{herd}.1.jsonl"))
}

fn lock(state_dir: &Path, herd: &str) -> PathBuf {
    state_dir.join("gates").join(format!("{herd}.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(head: &str) -> GateRun {
        GateRun {
            member: Some("lh-1".into()),
            head: head.into(),
            base: "origin/main".into(),
            base_sha: "b".repeat(40),
            queued: Some("2026-11-01T09:00:00Z".into()),
            started: "2026-11-01T09:01:00Z".into(),
            ended: "2026-11-01T09:05:00Z".into(),
            outcome: Outcome::Pass,
        }
    }

    #[test]
    fn a_full_file_rotates_once_so_reads_keep_the_newest_runs_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let line = serde_json::to_vec(&run("00000000")).unwrap().len() as u64 + 1;
        let per_file = ROTATE_AT.div_ceil(line) as usize;
        let heads: Vec<String> = (0..per_file * 2 + 1).map(|i| format!("{i:08x}")).collect();

        for head in &heads {
            record(dir.path(), "h", &run(head)).unwrap();
        }

        let (runs, warnings) = read(dir.path(), "h");
        assert_eq!(warnings, Vec::<String>::new());
        let read: Vec<&str> = runs.iter().map(|r| r.head.as_str()).collect();
        let kept: Vec<&str> = heads[per_file..].iter().map(String::as_str).collect();
        assert_eq!(read, kept);
    }

    #[test]
    fn an_unknown_outcome_and_a_torn_line_read_as_unknown_and_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        record(dir.path(), "h", &run("a")).unwrap();
        let path = live(dir.path(), "h");
        let later = serde_json::to_string(&run("b"))
            .unwrap()
            .replace("pass", "flaky");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(&format!("{later}\n{{\"head\":\n"));
        fs::write(&path, text).unwrap();

        let (runs, warnings) = read(dir.path(), "h");

        let outcomes: Vec<_> = runs.iter().map(|r| r.outcome.clone()).collect();
        assert_eq!(outcomes, [Outcome::Pass, Outcome::Unknown]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_run_recorded_after_a_torn_line_starts_a_line_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        record(dir.path(), "h", &run("a")).unwrap();
        let path = live(dir.path(), "h");
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"head\":").unwrap();

        record(dir.path(), "h", &run("b")).unwrap();

        let (runs, warnings) = read(dir.path(), "h");
        let heads: Vec<&str> = runs.iter().map(|r| r.head.as_str()).collect();
        assert_eq!(heads, ["a", "b"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_record_waits_while_another_writer_holds_the_herd_s_gates() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("gates")).unwrap();
        let held = Lock::try_take(File::create(lock(dir.path(), "h")).unwrap())
            .unwrap()
            .unwrap();
        let state = dir.path().to_path_buf();

        let writer = std::thread::spawn(move || record(&state, "h", &run("a")));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let while_held = read(dir.path(), "h").0.len();
        drop(held);
        writer.join().unwrap().unwrap();

        assert_eq!(while_held, 0);
        assert_eq!(read(dir.path(), "h").0.len(), 1);
    }

    #[test]
    fn a_herd_that_never_gated_reads_as_no_runs_and_no_warnings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path(), "h"), (vec![], vec![]));
    }
}
