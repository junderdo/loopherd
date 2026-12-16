//! A log held in memory and journaled to `<dir>/<herd>.jsonl`, one line per event or compaction, so a restart folds the same log back.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::herd_log::{Appended, Event, Fold, HerdLog, InProcessLog, LogError, Snapshot};
use crate::platform::{self, Create};

type Journals = BTreeMap<String, File>;

pub struct JournaledLog {
    dir: PathBuf,
    memory: InProcessLog,
    journals: Mutex<Journals>,
    broken: AtomicBool,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Compact { compact: u64 },
    Event { write_id: String, body: Value },
}

impl JournaledLog {
    pub fn open(dir: &Path, fold: Fold) -> Result<Self> {
        platform::create_private_dir_all(dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let log = JournaledLog {
            dir: dir.to_path_buf(),
            memory: InProcessLog::new(fold),
            journals: Mutex::default(),
            broken: AtomicBool::new(false),
        };
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let herd = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".jsonl"));
            if let Some(herd) = herd {
                log.replay(herd, &path)?;
            }
        }
        Ok(log)
    }

    fn replay(&self, herd: &str, path: &Path) -> Result<()> {
        let reader = BufReader::new(File::open(path)?);
        for (number, line) in reader.lines().enumerate() {
            let line: Line = serde_json::from_str(&line?)
                .with_context(|| format!("{}:{}", path.display(), number + 1))?;
            match line {
                Line::Compact { compact } => self
                    .memory
                    .compact(herd, compact)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?,
                Line::Event { write_id, body } => match self.memory.append(herd, &write_id, body) {
                    Ok(Appended::New(_)) => {}
                    other => bail!("{}:{}: replay gave {other:?}", path.display(), number + 1),
                },
            }
        }
        Ok(())
    }

    fn write_line(&self, journals: &mut Journals, herd: &str, line: &Line) -> Result<(), LogError> {
        if !journals.contains_key(herd) {
            let file = self.open_journal(herd).map_err(storage)?;
            journals.insert(herd.to_string(), file);
        }
        let mut text = serde_json::to_string(line).map_err(storage)?;
        text.push('\n');
        let file = journals.get_mut(herd).expect("inserted above");
        file.write_all(text.as_bytes()).map_err(storage)?;
        file.sync_data().map_err(storage)
    }

    fn open_journal(&self, herd: &str) -> std::io::Result<File> {
        let mut options = fs::OpenOptions::new();
        options.append(true);
        platform::open_with_mode(
            &mut options,
            &self.dir.join(format!("{herd}.jsonl")),
            0o600,
            Create::IfMissing,
        )
    }

    /// Locks the journals, refusing every write once one has failed: memory is then ahead of disk.
    fn writing(&self) -> Result<MutexGuard<'_, Journals>, LogError> {
        let journals = self.journals.lock().unwrap();
        match self.broken.load(Ordering::SeqCst) {
            true => Err(LogError::Internal(
                "a journal write failed; restart the authority".into(),
            )),
            false => Ok(journals),
        }
    }

    fn journal(&self, journals: &mut Journals, herd: &str, line: &Line) -> Result<(), LogError> {
        self.write_line(journals, herd, line)
            .inspect_err(|_| self.broken.store(true, Ordering::SeqCst))
    }
}

fn storage(e: impl std::fmt::Display) -> LogError {
    LogError::Internal(e.to_string())
}

impl HerdLog for JournaledLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        let mut journals = self.writing()?;
        let outcome = self.memory.append(herd, write_id, body.clone())?;
        if let Appended::New(_) = outcome {
            let line = Line::Event {
                write_id: write_id.to_string(),
                body,
            };
            self.journal(&mut journals, herd, &line)?;
        }
        Ok(outcome)
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.memory.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.memory.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        self.memory.herds()
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        let mut journals = self.writing()?;
        self.memory.compact(herd, through)?;
        self.journal(&mut journals, herd, &Line::Compact { compact: through })
    }
}
