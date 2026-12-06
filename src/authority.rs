//! The one place a herd's state is read and written (D211, D221). Outside
//! this module the ledger and the shepherd record go through an
//! [`Authority`], never their files.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};

use crate::ledger::{FileLedger, Ledger, Process};
use crate::shepherd_resume::{FileShepherd, NewResume, Place, Recorded};

pub trait Authority {
    fn ledger(&self) -> &dyn Ledger;
    fn ledger_mut(&mut self) -> &mut dyn Ledger;
    fn shepherd(&self) -> &dyn ShepherdRecord;
}

/// Where the shepherd's Claude last ran, and the handoff it resumes from.
/// `Sync`, as a broker's lanes share it.
pub trait ShepherdRecord: Sync {
    /// Replaces any earlier record with an unused one for `session` at
    /// `place`, whose pane runs `shell`.
    fn record(
        &self,
        place: &Place,
        shell: Option<Process>,
        session: &str,
        at: SystemTime,
    ) -> Result<()>;
    /// Runs `change` on the record at `place`, used or not, and saves what it
    /// changed; false when there's no record for `place`. See [`update`](dyn ShepherdRecord::update).
    fn update_with(&self, place: &Place, change: &mut dyn FnMut(&mut Recorded)) -> Result<bool>;
    /// The last record's place and the shell its pane ran, used or not.
    fn place(&self) -> Option<(Place, Option<Process>)>;
    /// Called on every session start at `place`; the context resuming the
    /// shepherd when this start is the `/clear` after its handoff.
    fn session_started(
        &self,
        place: &Place,
        input: &[u8],
        live_session: &dyn Fn(&str) -> String,
    ) -> Result<Option<String>>;
    /// The resume for a shepherd started afresh on the herdr at `socket`.
    fn new_resume(&self, socket: Option<&Path>) -> Result<Option<NewResume>>;
    /// Gives back a [`NewResume`] whose start failed.
    fn undo_resume(&self, resume: NewResume) -> Result<()>;
}

impl dyn ShepherdRecord + '_ {
    /// [`ShepherdRecord::update_with`], returning what `change` returns.
    pub fn update<T>(
        &self,
        place: &Place,
        change: impl FnOnce(&mut Recorded) -> T,
    ) -> Result<Option<T>> {
        let mut change = Some(change);
        let mut out = None;
        self.update_with(place, &mut |r| out = change.take().map(|c| c(r)))?;
        Ok(out)
    }
}

/// The state files on this machine, under `$XDG_STATE_HOME/loopherd`.
#[derive(Clone)]
pub struct EmbeddedAuthority {
    ledger: FileLedger,
    shepherd: FileShepherd,
}

impl EmbeddedAuthority {
    pub fn from_env() -> Result<Self> {
        Ok(Self::at(&state_dir_from_env()?))
    }

    pub fn at(state: &Path) -> Self {
        EmbeddedAuthority {
            ledger: FileLedger::new(state.join("ledger.json")),
            shepherd: FileShepherd::new(state),
        }
    }

    /// For state not yet behind the authority, which still names its files.
    pub fn state_dir(&self) -> &Path {
        self.shepherd.state()
    }

    /// The members' mailboxes, which are not yet behind the authority.
    pub fn reports_dir(&self) -> PathBuf {
        self.state_dir().join("reports")
    }

    /// The state dir, for a path handed to another process: a written
    /// handoff, the view's split pane. A test caps its callers.
    pub fn local_paths(&self) -> &Path {
        self.shepherd.state()
    }
}

impl Authority for EmbeddedAuthority {
    fn ledger(&self) -> &dyn Ledger {
        &self.ledger
    }

    fn ledger_mut(&mut self) -> &mut dyn Ledger {
        &mut self.ledger
    }

    fn shepherd(&self) -> &dyn ShepherdRecord {
        &self.shepherd
    }
}

/// A test's ledger, the in-memory one by default, and an in-memory shepherd
/// record that never sees a handoff, so it never resumes.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct MemAuthority<L = crate::ledger::MemLedger> {
    pub ledger: L,
    pub shepherd: std::sync::Arc<MemShepherd>,
}

#[cfg(test)]
impl<L: Ledger> MemAuthority<L> {
    pub fn new(ledger: L) -> Self {
        MemAuthority {
            ledger,
            shepherd: Default::default(),
        }
    }
}

#[cfg(test)]
impl<L: Ledger> Authority for MemAuthority<L> {
    fn ledger(&self) -> &dyn Ledger {
        &self.ledger
    }

    fn ledger_mut(&mut self) -> &mut dyn Ledger {
        &mut self.ledger
    }

    fn shepherd(&self) -> &dyn ShepherdRecord {
        &*self.shepherd
    }
}

#[cfg(test)]
#[derive(Default)]
pub struct MemShepherd(std::sync::Mutex<Option<MemRecord>>);

#[cfg(test)]
struct MemRecord {
    place: Place,
    shell: Option<Process>,
    used: bool,
    restart: crate::shepherd_resume::Restart,
}

#[cfg(test)]
impl ShepherdRecord for MemShepherd {
    fn record(&self, place: &Place, shell: Option<Process>, _: &str, _: SystemTime) -> Result<()> {
        *self.0.lock().unwrap() = Some(MemRecord {
            place: place.clone(),
            shell,
            used: false,
            restart: Default::default(),
        });
        Ok(())
    }

    fn update_with(&self, place: &Place, change: &mut dyn FnMut(&mut Recorded)) -> Result<bool> {
        let mut record = self.0.lock().unwrap();
        let Some(record) = record.as_mut().filter(|r| r.place == *place) else {
            return Ok(false);
        };
        let mut recorded = Recorded {
            used: record.used,
            handoff_written: false,
            handoff_skipped: None,
            restart: record.restart.clone(),
        };
        change(&mut recorded);
        record.restart = recorded.restart;
        Ok(true)
    }

    fn place(&self) -> Option<(Place, Option<Process>)> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| (r.place.clone(), r.shell))
    }

    fn session_started(
        &self,
        _: &Place,
        _: &[u8],
        _: &dyn Fn(&str) -> String,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    fn new_resume(&self, _: Option<&Path>) -> Result<Option<NewResume>> {
        Ok(None)
    }

    fn undo_resume(&self, _: NewResume) -> Result<()> {
        Ok(())
    }
}

/// `$XDG_STATE_HOME/loopherd`, defaulting to `~/.local/state/loopherd`.
pub fn state_dir_from_env() -> Result<PathBuf> {
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".local/state")
        }
    };
    Ok(state.join("loopherd"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use crate::ledger::AgentRecord;

    fn place() -> Place {
        Place {
            pane: "w1:p1".into(),
            socket: "/run/herdr.sock".into(),
            process: Process {
                pid: 30,
                start: 300,
            },
        }
    }

    fn record(name: &str) -> AgentRecord {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "pane_id": "w1:p2",
            "session_id": null,
            "repo": "/src/repo",
            "worktree": null,
            "workspace": "w1",
            "prompt": null,
            "prompt_sent": false,
            "created": "2026-12-05T00:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn the_ledger_is_read_from_and_written_to_ledger_json_in_the_state_dir() {
        let state = tempfile::tempdir().unwrap();
        let earlier = BTreeMap::from([("lh-1".to_string(), record("lh-1"))]);
        fs::write(
            state.path().join("ledger.json"),
            serde_json::to_vec(&earlier).unwrap(),
        )
        .unwrap();
        let mut authority = EmbeddedAuthority::at(state.path());

        assert_eq!(authority.ledger().entries().unwrap(), earlier);
        authority.ledger_mut().record(record("lh-2")).unwrap();

        let saved: BTreeMap<String, AgentRecord> =
            serde_json::from_slice(&fs::read(state.path().join("ledger.json")).unwrap()).unwrap();
        assert_eq!(saved.keys().collect::<Vec<_>>(), ["lh-1", "lh-2"]);
    }

    #[test]
    fn the_shepherd_record_is_shepherd_json_in_the_state_dir() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let at = humantime::parse_rfc3339("2026-12-05T10:00:00Z").unwrap();

        authority
            .shepherd()
            .record(&place(), None, "s-1", at)
            .unwrap();

        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(state.path().join("shepherd.json")).unwrap()).unwrap();
        assert_eq!(saved["pane"], "w1:p1");
        assert_eq!(saved["session"], "s-1");
        assert_eq!(saved["used"], false);
        assert_eq!(authority.shepherd().place(), Some((place(), None)));
    }

    #[test]
    fn an_update_hands_back_what_its_change_returns_and_none_without_a_record() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let shepherd = authority.shepherd();
        assert_eq!(shepherd.update(&place(), |r| r.used).unwrap(), None);

        shepherd
            .record(&place(), None, "s-1", SystemTime::now())
            .unwrap();

        assert_eq!(shepherd.update(&place(), |r| r.used).unwrap(), Some(false));
    }

    /// The paths a process hands to another, which an authority off this
    /// machine can't serve; any new caller must be added here on purpose.
    const LOCAL_PATHS_CALLERS: &[(&str, &str)] = &[
        // The handoff writer.
        ("main.rs", "run_handoff"),
        // The view's split pane, pinned to this state dir.
        ("main.rs", "run_view"),
    ];

    #[test]
    fn only_paths_handed_to_another_process_come_from_local_paths() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for path in rust_files(&src) {
            let file = path
                .strip_prefix(&src)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            if file == "authority.rs" {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            let mut function = "";
            for line in text.lines() {
                if line.trim_start() == "mod tests {" {
                    break;
                }
                if let Some(name) = function_named(line) {
                    function = name;
                }
                let allowed = LOCAL_PATHS_CALLERS
                    .iter()
                    .any(|&(f, func)| f == file && func == function);
                if line.contains("local_paths(") && !allowed {
                    strays.push(format!("{file}: {function}"));
                }
            }
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    fn rust_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = vec![];
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(rust_files(&path));
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
        files
    }

    fn function_named(line: &str) -> Option<&str> {
        let (_, rest) = line.split_once("fn ")?;
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
        (end > 0).then(|| &rest[..end])
    }

    #[test]
    fn the_local_paths_check_names_the_function_a_call_is_in() {
        assert_eq!(
            function_named("fn run_handoff() -> Result<i32> {"),
            Some("run_handoff")
        );
        assert_eq!(function_named("    pub fn at<T>(x: T) {"), Some("at"));
        assert_eq!(function_named("let x = y.local_paths();"), None);
    }
}
