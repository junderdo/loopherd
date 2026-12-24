//! Each herd's gate runs, appended one JSON line per run to
//! `gates/<herd>.jsonl` under the state dir, for `stats` to read: the
//! embedded authority's [`Gates`].

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::authority::{Gates, Moved, Step, Stored, move_all};
use crate::lock::Lock;

/// The live file moves aside to `<herd>.jsonl.1` past this, replacing the one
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

/// The gate runs kept in the state dir's `gates/`, one file per herd.
#[derive(Clone)]
pub struct FileGates {
    dir: PathBuf,
}

impl FileGates {
    pub fn new(state: &Path) -> FileGates {
        FileGates {
            dir: state.join("gates"),
        }
    }

    fn live(&self, herd: &str) -> PathBuf {
        self.dir.join(format!("{herd}.jsonl"))
    }

    /// No herd's live file can be named this, as `<herd>.1.jsonl` would be herd `<herd>.1`'s.
    fn rotated(&self, herd: &str) -> PathBuf {
        self.dir.join(format!("{herd}.jsonl.1"))
    }

    fn lock(&self, herd: &str) -> PathBuf {
        self.dir.join(format!("{herd}.lock"))
    }
}

impl Gates for FileGates {
    fn record(&self, herd: &str, run: &GateRun) -> Result<()> {
        let path = self.live(herd);
        let dir = &self.dir;
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let lock_path = self.lock(herd);
        let lock_file = crate::lock::open(&lock_path)
            .with_context(|| format!("open {}", lock_path.display()))?;
        // Two brokers can gate in one herd; unlocked, one's rotation renames the
        // other's fresh live file over the rotated runs.
        let _held = Lock::wait(lock_file, crate::lock::BRIEF)
            .with_context(|| format!("lock {}", lock_path.display()))?;
        if fs::metadata(&path).is_ok_and(|m| m.len() >= ROTATE_AT) {
            fs::rename(&path, self.rotated(herd))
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

    fn read(&self, herd: &str) -> (Vec<GateRun>, Vec<String>) {
        let mut runs = vec![];
        let mut warnings = vec![];
        for path in [self.rotated(herd), self.live(herd)] {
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

    /// Leaves `old`'s lock file, which a broker finishing a gate may still hold.
    fn rename(&self, old: &str, new: &str, step: Step) -> Result<Vec<Moved>> {
        let pairs = [
            (self.rotated(old), self.rotated(new)),
            (self.live(old), self.live(new)),
        ];
        move_all(&pairs, step)
    }

    fn stored(&self, herd: &str) -> Result<Vec<Stored>> {
        let mut stored = vec![];
        for path in [self.rotated(herd), self.live(herd), self.lock(herd)] {
            stored.extend(Stored::at(&path)?);
        }
        Ok(stored)
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        stored.delete_file(&self.dir)
    }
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

#[cfg(all(test, unix))]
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
            FileGates::new(dir.path()).record("h", &run(head)).unwrap();
        }

        let (runs, warnings) = FileGates::new(dir.path()).read("h");
        assert_eq!(warnings, Vec::<String>::new());
        let read: Vec<&str> = runs.iter().map(|r| r.head.as_str()).collect();
        let kept: Vec<&str> = heads[per_file..].iter().map(String::as_str).collect();
        assert_eq!(read, kept);
    }

    #[test]
    fn an_unknown_outcome_and_a_torn_line_read_as_unknown_and_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        FileGates::new(dir.path()).record("h", &run("a")).unwrap();
        let path = FileGates::new(dir.path()).live("h");
        let later = serde_json::to_string(&run("b"))
            .unwrap()
            .replace("pass", "flaky");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(&format!("{later}\n{{\"head\":\n"));
        fs::write(&path, text).unwrap();

        let (runs, warnings) = FileGates::new(dir.path()).read("h");

        let outcomes: Vec<_> = runs.iter().map(|r| r.outcome.clone()).collect();
        assert_eq!(outcomes, [Outcome::Pass, Outcome::Unknown]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_run_recorded_after_a_torn_line_starts_a_line_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        FileGates::new(dir.path()).record("h", &run("a")).unwrap();
        let path = FileGates::new(dir.path()).live("h");
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"head\":").unwrap();

        FileGates::new(dir.path()).record("h", &run("b")).unwrap();

        let (runs, warnings) = FileGates::new(dir.path()).read("h");
        let heads: Vec<&str> = runs.iter().map(|r| r.head.as_str()).collect();
        assert_eq!(heads, ["a", "b"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    fn heads(runs: &[GateRun]) -> Vec<&str> {
        runs.iter().map(|r| r.head.as_str()).collect()
    }

    /// Records runs into `herd` until its live file reaches [`ROTATE_AT`],
    /// returning their heads.
    fn fill(gates: &FileGates, herd: &str) -> Vec<String> {
        let mut heads = vec![];
        while fs::metadata(gates.live(herd)).map_or(0, |m| m.len()) < ROTATE_AT {
            let head = format!("{herd}-{:06}", heads.len());
            gates.record(herd, &run(&head)).unwrap();
            heads.push(head);
        }
        heads
    }

    #[test]
    fn a_herd_named_like_another_s_rotation_keeps_its_runs_apart() {
        let dir = tempfile::tempdir().unwrap();
        let gates = FileGates::new(dir.path());
        let dotted = fill(&gates, "x.1");
        fill(&gates, "x");
        gates.record("x", &run("rotates-x")).unwrap();

        let (runs, warnings) = gates.read("x.1");
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(heads(&runs), dotted);

        for stored in gates.stored("x").unwrap() {
            gates.delete(&stored).unwrap();
        }
        assert_eq!(gates.read("x"), (vec![], vec![]));
        assert_eq!(heads(&gates.read("x.1").0), dotted);
    }

    #[test]
    fn a_record_rotates_and_appends_only_once_it_holds_the_herd_s_gates() {
        let dir = tempfile::tempdir().unwrap();
        let gates = FileGates::new(dir.path());
        let mut seeded = fill(&gates, "h");
        let held = Lock::try_take(crate::lock::open(&gates.lock("h")).unwrap())
            .unwrap()
            .unwrap();
        let (started, writer_started) = std::sync::mpsc::channel();
        let writer = std::thread::spawn({
            let gates = gates.clone();
            move || {
                started.send(()).unwrap();
                gates.record("h", &run("new"))
            }
        });

        writer_started.recv().unwrap();
        // Only gives the writer time to block; a rotation outside the lock
        // would move the seeded runs before the holder's append.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut holders = serde_json::to_vec(&run("holder")).unwrap();
        holders.push(b'\n');
        let mut live = OpenOptions::new()
            .create(true)
            .append(true)
            .open(gates.live("h"))
            .unwrap();
        live.write_all(&holders).unwrap();
        drop(held);
        writer.join().unwrap().unwrap();

        seeded.push("holder".into());
        let runs_in = |path: PathBuf| -> Vec<GateRun> {
            let text = fs::read_to_string(path).unwrap();
            text.lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        };
        assert_eq!(heads(&runs_in(gates.rotated("h"))), seeded);
        assert_eq!(heads(&runs_in(gates.live("h"))), ["new"]);
    }

    #[test]
    fn a_herd_that_never_gated_reads_as_no_runs_and_no_warnings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(FileGates::new(dir.path()).read("h"), (vec![], vec![]));
    }
}
