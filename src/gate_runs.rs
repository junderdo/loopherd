//! Each herd's gate runs, appended one JSON line per run to
//! `gates/<herd>.jsonl` under the state dir, for `stats` to read.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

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
    if fs::metadata(&path).is_ok_and(|m| m.len() >= ROTATE_AT) {
        fs::rename(&path, rotated(state_dir, herd))
            .with_context(|| format!("rotate {}", path.display()))?;
    }
    let mut line = serde_json::to_vec(run)?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let written = file
        .write(&line)
        .with_context(|| format!("append to {}", path.display()))?;
    if written != line.len() {
        bail!("short write to {}", path.display());
    }
    Ok(())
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

fn live(state_dir: &Path, herd: &str) -> PathBuf {
    state_dir.join("gates").join(format!("{herd}.jsonl"))
}

fn rotated(state_dir: &Path, herd: &str) -> PathBuf {
    state_dir.join("gates").join(format!("{herd}.1.jsonl"))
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
    fn a_herd_that_never_gated_reads_as_no_runs_and_no_warnings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path(), "h"), (vec![], vec![]));
    }
}
