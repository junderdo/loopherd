//! The shepherd's resume after its handoff. The watch that tells it to hand
//! off records where its Claude runs and which session it measured; the
//! first `/clear` of that session after the handoff is written gets told,
//! through the SessionStart hook, to resume.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::authority::{Handoffs, ShepherdRecord};
use crate::context;
use crate::handoff::FileHandoffs;
use crate::ledger::Process;
use crate::lock::Lock;
use crate::replace;
use crate::report::Stop;

/// Where the shepherd's Claude runs. A `/clear` keeps the process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub pane: String,
    pub socket: PathBuf,
    pub process: Process,
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    place: Place,
    /// The pane's shell, which outlives a Claude restarted in the pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<Process>,
    session: String,
    /// The session the process last started since the record, which a
    /// `/clear` hook can't see: its input names only the new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    at: String,
    used: bool,
    #[serde(flatten)]
    restart: Restart,
}

/// What the shepherd's self-restart keeps in the record. Times are RFC 3339.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Restart {
    /// The shepherd's last stop at the recorded place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopAt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_restart: Option<Attempt>,
    /// When a self-restart last sent `/clear`; carried into later records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_self_restart: Option<String>,
    /// When the human was told no handoff followed this record's handoff line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_handoff_notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopAt {
    pub at: String,
    #[serde(flatten)]
    pub stop: Stop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub armed: String,
    pub state: AttemptState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Its waiter was started, so a pending attempt really is waiting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiter_started: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    Pending,
    Cancelled,
    Restarting,
    Restarted,
    GaveUp,
}

/// The record at a place, as [`update`] hands it over.
pub struct Recorded {
    /// When the handoff line was recorded.
    pub at: Option<SystemTime>,
    pub used: bool,
    /// `handoffs/shepherd.md` was written after the record, so a `/clear` resumes from it.
    pub handoff_written: bool,
    /// Why no handoff counts as written, when one was skipped as older than `prev.md`.
    pub handoff_skipped: Option<String>,
    pub restart: Restart,
}

/// Replaces any earlier record with an unused one for `session` at `place`,
/// whose pane runs `shell`. An unused record of the same session and place
/// keeps its time, so a repeated handoff line can't postdate a handoff
/// already written. The last self-restart's time carries over from the
/// record replaced.
fn record(
    s: &FileShepherd,
    place: &Place,
    shell: Option<Process>,
    session: &str,
    at: SystemTime,
) -> Result<()> {
    let _lock = lock(s)?;
    let earlier = last_record(s);
    let record = match earlier {
        Some(earlier) if !earlier.used && earlier.session == session && earlier.place == *place => {
            Record {
                shell: earlier.shell.or(shell),
                ..earlier
            }
        }
        earlier => Record {
            restart: Restart {
                last_self_restart: earlier.and_then(|e| e.restart.last_self_restart),
                ..Restart::default()
            },
            place: place.clone(),
            shell,
            session: session.into(),
            current: None,
            at: humantime::format_rfc3339_nanos(at).to_string(),
            used: false,
        },
    };
    write(s, &record)
}

/// Holds the record for one read and rewrite: hooks and the self-restart waiter share it.
fn lock(s: &FileShepherd) -> Result<Lock> {
    let state = &s.state;
    let path = state.join(format!("{}.json.lock", s.name));
    fs::create_dir_all(state).with_context(|| format!("create {}", state.display()))?;
    let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
}

/// Runs `change` on the record at `place`, used or not, under its lock, and
/// saves what it changed; `None` when there's no record for `place`.
fn update<T>(
    s: &FileShepherd,
    place: &Place,
    change: impl FnOnce(&mut Recorded) -> T,
) -> Result<Option<T>> {
    let _lock = lock(s)?;
    let Some(mut record) = read_any(s, place)? else {
        return Ok(None);
    };
    let mut recorded = Recorded {
        at: humantime::parse_rfc3339(&record.at).ok(),
        used: record.used,
        handoff_written: handoff_written_after(s, &record.at)?.is_some(),
        handoff_skipped: s.handoffs.skipped(&s.name),
        restart: record.restart.clone(),
    };
    let out = change(&mut recorded);
    if recorded.restart != record.restart {
        record.restart = recorded.restart;
        write(s, &record)?;
    }
    Ok(Some(out))
}

fn write(s: &FileShepherd, record: &Record) -> Result<()> {
    let state = &s.state;
    let path = s.record_path();
    let written = || format!("write {}", path.display());
    fs::create_dir_all(state).with_context(written)?;
    let mut temp = tempfile::NamedTempFile::new_in(state).with_context(written)?;
    serde_json::to_writer_pretty(&mut temp, record).with_context(written)?;
    replace::persist(temp.into_temp_path(), &path).with_context(written)
}

/// The last record's place and the shell its pane ran, used or not.
fn recorded_place_and_shell(s: &FileShepherd) -> Result<Option<(Place, Option<Process>)>> {
    Ok(read_last_record(s)?.map(|r| (r.place, r.shell)))
}

/// The record, used or not; `None` when missing or it won't parse.
fn last_record(s: &FileShepherd) -> Option<Record> {
    read_last_record(s).ok().flatten()
}

/// The record, used or not; `None` when missing.
fn read_last_record(s: &FileShepherd) -> Result<Option<Record>> {
    let path = s.record_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let record =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(record))
}

/// The unused record for `place`; see [`read_any`].
fn read(s: &FileShepherd, place: &Place) -> Result<Option<Record>> {
    Ok(read_any(s, place)?.filter(|r| !r.used))
}

/// The record for `place`, used or not. A record that isn't JSON, or names
/// another pane or socket, is none; one for this pane and socket that won't
/// parse is an error.
fn read_any(s: &FileShepherd, place: &Place) -> Result<Option<Record>> {
    let path = s.record_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Ok(None);
    };
    let socket = place.socket.to_str();
    if value["pane"].as_str() != Some(place.pane.as_str()) || value["socket"].as_str() != socket {
        return Ok(None);
    }
    let record: Record =
        serde_json::from_value(value).with_context(|| format!("parse {}", path.display()))?;
    Ok((record.place == *place).then_some(record))
}

/// A shepherd's record, `<name>.json` in a state dir, which also holds its
/// handoff in `handoffs/<name>/`.
#[derive(Clone)]
pub struct FileShepherd {
    state: PathBuf,
    name: String,
    handoffs: FileHandoffs,
}

impl FileShepherd {
    /// The default shepherd's: `shepherd.json` and `handoffs/shepherd/`.
    pub fn new(state: &Path) -> Self {
        Self::named(state, context::SHEPHERD)
    }

    /// `name`'s, `shepherd` or `shepherd-<name>`.
    pub fn named(state: &Path, name: &str) -> Self {
        FileShepherd {
            state: state.to_path_buf(),
            name: name.into(),
            handoffs: FileHandoffs::new(state),
        }
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    fn record_path(&self) -> PathBuf {
        self.state.join(format!("{}.json", self.name))
    }
}

/// The shepherds with a record in `state`, each named one before the
/// default. A claim retires other names' records of its pane, so two
/// records name one pane only until its session's next claim.
pub fn recorded(state: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(state) else {
        return vec![];
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|file| file.strip_suffix(".json").map(str::to_string))
        .filter(|name| context::valid_shepherd_name(name))
        .collect();
    names.sort_by_key(|name| (name == context::SHEPHERD, name.clone()));
    names
}

impl ShepherdRecord for FileShepherd {
    fn name(&self) -> &str {
        &self.name
    }

    fn named(&self) -> Vec<Box<dyn ShepherdRecord>> {
        let names = recorded(&self.state).into_iter();
        let named = names.filter(|name| name != context::SHEPHERD);
        named.map(|name| self.of(&name)).collect()
    }

    fn of(&self, name: &str) -> Box<dyn ShepherdRecord> {
        Box::new(FileShepherd::named(&self.state, name))
    }

    fn record(
        &self,
        place: &Place,
        shell: Option<Process>,
        session: &str,
        at: SystemTime,
    ) -> Result<()> {
        record(self, place, shell, session, at)
    }

    fn forget(&self) -> Result<()> {
        let _lock = lock(self)?;
        let path = self.record_path();
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    fn update_with(&self, place: &Place, change: &mut dyn FnMut(&mut Recorded)) -> Result<bool> {
        Ok(update(self, place, change)?.is_some())
    }

    fn recorded_place(&self) -> Result<Option<(Place, Option<Process>)>> {
        recorded_place_and_shell(self)
    }

    fn session_started(
        &self,
        place: &Place,
        input: &[u8],
        live_session: &dyn Fn(&str) -> String,
    ) -> Result<Option<String>> {
        session_started(self, place, input, live_session)
    }

    fn new_resume(&self, socket: Option<&Path>) -> Result<Option<NewResume>> {
        new_shepherd_resume(self, socket)
    }

    fn undo_resume(&self, resume: NewResume) -> Result<()> {
        resume.undo(self)
    }
}

/// Called on every session start at `place`. Returns the context resuming the
/// shepherd for a `clear` of the recorded session (or one `live_session`
/// resolves to the same live session) once a handoff was written after the
/// record; marks the record used, then moves the handoff to
/// `shepherd.prev.md`, so a failed move leaves it where the fallback names it.
/// Any other start only follows the process to the session it started.
fn session_started(
    s: &FileShepherd,
    place: &Place,
    input: &[u8],
    live_session: &dyn Fn(&str) -> String,
) -> Result<Option<String>> {
    let Some((source, started)) = parse(input) else {
        return Ok(None);
    };
    let _lock = lock(s)?;
    let Some(mut record) = read(s, place)? else {
        return Ok(None);
    };
    let cleared = record.current.as_deref().unwrap_or(&record.session);
    let of_the_recorded = live_session(cleared) == live_session(&record.session);
    let written = match source == "clear" && of_the_recorded {
        true => handoff_written_after(s, &record.at)?,
        false => None,
    };
    let Some((handoff, written)) = written else {
        if record.current.as_deref() != Some(started.as_str()) {
            record.current = Some(started);
            write(s, &record)?;
        }
        return Ok(None);
    };
    record.used = true;
    record.current = Some(started);
    write(s, &record)?;
    let (resume, _) = resume_from_moved_handoff(s, &handoff, written)?;
    let restarting = record.restart.self_restart.as_ref().map(|a| a.state);
    Ok(Some(match restarting {
        Some(AttemptState::Restarting) => format!(
            "{resume} You restarted yourself after your handoff ([shepherd] self_restart); \
             say so in your first message."
        ),
        _ => resume,
    }))
}

/// A shepherd started afresh resuming from the handoff, which
/// [`NewResume::undo`] gives back when the start fails.
pub struct NewResume {
    pub prompt: String,
    /// Where [`NewResume::undo`] puts the handoff back.
    pub handoff: PathBuf,
    /// Where the handoff is set aside while the resume holds it.
    pub read: PathBuf,
}

impl NewResume {
    /// Moves the handoff back from where it was set aside and unmarks the record.
    fn undo(self, s: &FileShepherd) -> Result<()> {
        let _lock = lock(s)?;
        s.handoffs.restore(&self.read, &self.handoff)?;
        match last_record(s) {
            Some(mut record) => {
                record.used = false;
                write(s, &record)
            }
            None => Ok(()),
        }
    }
}

/// The resume for a shepherd started afresh on the herdr at `socket`, when
/// the last record is unused and names that socket, its Claude never moved to
/// another session, and `handoffs/shepherd.md` was written after it: marks the
/// record used and moves the handoff as a resume does. A moved session means
/// the handoff was already acted on.
fn new_shepherd_resume(s: &FileShepherd, socket: Option<&Path>) -> Result<Option<NewResume>> {
    let _lock = lock(s)?;
    let Some(mut record) = last_record(s) else {
        return Ok(None);
    };
    let moved_on = record
        .current
        .as_ref()
        .is_some_and(|c| *c != record.session);
    let here = socket == Some(record.place.socket.as_path());
    if record.used || moved_on || !here {
        return Ok(None);
    }
    let Some((handoff, written)) = handoff_written_after(s, &record.at)? else {
        return Ok(None);
    };
    record.used = true;
    write(s, &record)?;
    let (prompt, read) = resume_from_moved_handoff(s, &handoff, written)?;
    Ok(Some(NewResume {
        prompt,
        handoff,
        read,
    }))
}

/// Sets `handoff` aside and returns the context that resumes the shepherd
/// from it, with where it now is.
fn resume_from_moved_handoff(
    s: &FileShepherd,
    handoff: &Path,
    written: SystemTime,
) -> Result<(String, PathBuf)> {
    let aside = s.handoffs.set_aside(&s.name, handoff)?;
    let read = aside.prev;
    let warning = aside
        .warning
        .map_or(String::new(), |w| format!(" loopherd warning: {w}"));
    let who = match s.name.as_str() {
        context::SHEPHERD => "the loopherd shepherd".to_string(),
        named => format!("the loopherd shepherd {named}"),
    };
    let prompt = format!(
        "You are {who}, resuming after your handoff. Run `loopherd --skill --section shepherd`, \
         read your handoff at {} (written {}), run `loopherd status` and \
         `loopherd reports --all --tail 40` (for a fuller history, `--since <time>` or plain \
         `--all`), re-arm your watch, read the shepherd runbook of the repo you run in and of \
         each repo your herds sit in (the herd file's `repo =`), where each has one \
         (`docs/agents/shepherd.md` unless that repo's AGENTS.md says otherwise), and \
         continue from the handoff's next steps, each by \
         the procedure in the runbook of the step's repo (the repo its work is in), \
         else in the runbook of the repo you run in, else the handoff's method; where the \
         runbook it falls to and the handoff disagree, that runbook wins.{warning}",
        read.display(),
        humantime::format_rfc3339_seconds(written),
    );
    Ok((prompt, read))
}

/// The handoff and when it was written, if after the record's time `at`.
fn handoff_written_after(s: &FileShepherd, at: &str) -> Result<Option<(PathBuf, SystemTime)>> {
    let Some(handoff) = s.handoffs.find(&s.name) else {
        return Ok(None);
    };
    let Some(written) = s.handoffs.written_at(&handoff)? else {
        return Ok(None);
    };
    let at = humantime::parse_rfc3339(at)
        .with_context(|| format!("parse the time in {}", s.record_path().display()))?;
    Ok((written > at).then_some((handoff, written)))
}

fn parse(input: &[u8]) -> Option<(String, String)> {
    let input: Value = serde_json::from_slice(input).ok()?;
    let source = input.get("source")?.as_str()?;
    let session = input.get("session_id")?.as_str()?;
    (!session.is_empty()).then(|| (source.to_string(), session.to_string()))
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_record_saved_while_another_process_reads_the_last_one_waits_the_reader_out() {
        let state = tempfile::tempdir().unwrap();
        let shepherd = FileShepherd::new(state.path());
        let place = Place {
            pane: "w1:p1".into(),
            socket: "herdr.sock".into(),
            process: Process {
                pid: 30,
                start: 300,
            },
        };
        let save = |session| record(&shepherd, &place, None, session, SystemTime::now());
        save("first").unwrap();
        let reader = fs::File::open(shepherd.record_path()).unwrap();

        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(reader);
            });
            save("second").unwrap();
        });

        assert_eq!(last_record(&shepherd).unwrap().session, "second");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;

    fn record(
        state: &Path,
        place: &Place,
        shell: Option<Process>,
        session: &str,
        at: SystemTime,
    ) -> Result<()> {
        super::record(&FileShepherd::new(state), place, shell, session, at)
    }

    fn record_path(state: &Path) -> PathBuf {
        FileShepherd::new(state).record_path()
    }

    fn recorded_place_and_shell(state: &Path) -> Option<(Place, Option<Process>)> {
        super::recorded_place_and_shell(&FileShepherd::new(state)).unwrap()
    }

    fn handoff_path(state: &Path) -> PathBuf {
        crate::handoff::path(state, context::SHEPHERD)
    }

    const RECORDED_AT: &str = "2026-11-18T10:00:00Z";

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

    fn start(source: &str) -> Vec<u8> {
        start_of(source, "new")
    }

    fn start_of(source: &str, session: &str) -> Vec<u8> {
        format!(
            r#"{{"hook_event_name":"SessionStart","source":"{source}","session_id":"{session}"}}"#
        )
        .into_bytes()
    }

    /// A session start where no session continued in another.
    fn resume(state: &Path, place: &Place, input: &[u8]) -> Result<Option<String>> {
        FileShepherd::new(state).session_started(place, input, &|s| s.to_string())
    }

    fn at(time: &str) -> SystemTime {
        humantime::parse_rfc3339(time).unwrap()
    }

    /// A state dir with a record at [`RECORDED_AT`] and a handoff written at `handoff_at`.
    fn handed_off(handoff_at: &str) -> tempfile::TempDir {
        let state = tempfile::tempdir().unwrap();
        record(state.path(), &place(), None, "s-old", at(RECORDED_AT)).unwrap();
        write_handoff(state.path(), handoff_at);
        state
    }

    fn write_handoff(state: &Path, written: &str) {
        let path = handoff_path(state);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "## State\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at(written))
            .unwrap();
    }

    fn saved(state: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(record_path(state)).unwrap()).unwrap()
    }

    #[test]
    fn undoing_a_new_resume_gives_the_handoff_back_in_either_layout() {
        for flat in [false, true] {
            let state = handed_off("2026-11-18T10:05:00Z");
            let handoffs = state.path().join("handoffs");
            let handoff = match flat {
                true => handoffs.join("shepherd.md"),
                false => handoffs.join("shepherd/handoff.md"),
            };
            fs::rename(handoff_path(state.path()), &handoff).unwrap();
            let shepherd = FileShepherd::new(state.path());

            let resume = shepherd
                .new_resume(Some(Path::new("/run/herdr.sock")))
                .unwrap()
                .unwrap();
            assert!(!handoff.exists(), "flat: {flat}");
            shepherd.undo_resume(resume).unwrap();

            assert_eq!(fs::read_to_string(&handoff).unwrap(), "## State\n");
            assert!(!handoffs.join("shepherd/prev.md").exists(), "flat: {flat}");
            assert_eq!(shepherd.handoffs.find(context::SHEPHERD), Some(handoff));
            assert_eq!(saved(state.path())["used"], false);
        }
    }

    #[test]
    fn a_flat_handoff_an_older_release_wrote_is_resumed_from_and_moved_to_prev() {
        let state = handed_off("2026-11-18T10:05:00Z");
        let handoffs = state.path().join("handoffs");
        fs::rename(handoff_path(state.path()), handoffs.join("shepherd.md")).unwrap();

        let told = resume(state.path(), &place(), &start("clear"))
            .unwrap()
            .unwrap();

        let prev = handoffs.join("shepherd/prev.md");
        assert_eq!(fs::read_to_string(&prev).unwrap(), "## State\n");
        assert!(!handoffs.join("shepherd.md").exists());
        assert!(told.contains(&format!("read your handoff at {}", prev.display())));
        assert!(told.contains("(written 2026-11-18T10:05:00Z)"));
    }

    #[test]
    fn a_clear_at_the_recorded_place_resumes_from_the_moved_handoff() {
        let state = handed_off("2026-11-18T10:05:00Z");

        let told = resume(state.path(), &place(), &start("clear"))
            .unwrap()
            .unwrap();

        let prev = state.path().join("handoffs/shepherd/prev.md");
        assert!(prev.is_file());
        assert!(!handoff_path(state.path()).exists());
        assert!(told.contains(&format!("read your handoff at {}", prev.display())));
        assert!(told.contains("(written 2026-11-18T10:05:00Z)"));
        for step in [
            "`loopherd --skill --section shepherd`",
            "`loopherd status`",
            "`loopherd reports --all --tail 40`",
            "re-arm your watch",
            "next steps",
        ] {
            assert!(told.contains(step), "{step}: {told}");
        }
        assert_eq!(saved(state.path())["used"], true);
    }

    #[test]
    fn a_second_clear_after_a_resume_adds_nothing() {
        let state = handed_off("2026-11-18T10:05:00Z");
        assert!(
            resume(state.path(), &place(), &start("clear"))
                .unwrap()
                .is_some()
        );
        write_handoff(state.path(), "2026-11-18T11:00:00Z");

        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );
        assert!(handoff_path(state.path()).is_file());
    }

    #[test]
    fn only_a_clear_resumes() {
        for source in ["startup", "resume", "compact"] {
            let state = handed_off("2026-11-18T10:05:00Z");
            assert_eq!(
                resume(state.path(), &place(), &start(source)).unwrap(),
                None,
                "{source}"
            );
            assert!(handoff_path(state.path()).is_file(), "{source}");
            assert_eq!(saved(state.path())["used"], false, "{source}");
        }
    }

    #[test]
    fn another_pane_socket_or_claude_process_adds_nothing() {
        let others = [
            Place {
                pane: "w1:p2".into(),
                ..place()
            },
            Place {
                socket: "/run/other.sock".into(),
                ..place()
            },
            Place {
                process: Process {
                    pid: 31,
                    start: 310,
                },
                ..place()
            },
            Place {
                process: Process {
                    pid: 30,
                    start: 301,
                },
                ..place()
            },
        ];
        for other in others {
            let state = handed_off("2026-11-18T10:05:00Z");
            assert_eq!(
                resume(state.path(), &other, &start("clear")).unwrap(),
                None,
                "{other:?}"
            );
            assert!(handoff_path(state.path()).is_file());
            assert_eq!(saved(state.path())["used"], false);
        }
    }

    #[test]
    fn a_handoff_not_written_after_the_record_adds_nothing() {
        for written in ["2026-11-18T09:00:00Z", RECORDED_AT] {
            let state = handed_off(written);
            assert_eq!(
                resume(state.path(), &place(), &start("clear")).unwrap(),
                None,
                "{written}"
            );
            assert_eq!(saved(state.path())["used"], false);
        }
    }

    #[test]
    fn no_record_or_no_handoff_adds_nothing() {
        let state = tempfile::tempdir().unwrap();
        write_handoff(state.path(), "2026-11-18T10:05:00Z");
        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );

        let state = tempfile::tempdir().unwrap();
        record(state.path(), &place(), None, "s-old", at(RECORDED_AT)).unwrap();
        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );
        assert_eq!(saved(state.path())["used"], false);
    }

    #[test]
    fn a_new_record_replaces_a_used_one_and_never_expires() {
        let state = handed_off("2026-11-18T10:05:00Z");
        assert!(
            resume(state.path(), &place(), &start("clear"))
                .unwrap()
                .is_some()
        );

        let later = at("2026-11-20T10:00:00Z");
        record(state.path(), &place(), None, "s-next", later).unwrap();
        write_handoff(state.path(), "2026-12-25T10:00:00Z");

        assert!(
            resume(state.path(), &place(), &start("clear"))
                .unwrap()
                .is_some()
        );
        assert_eq!(saved(state.path())["session"], "s-next");
    }

    #[test]
    fn a_repeated_record_of_the_same_unused_session_fills_in_its_shell() {
        let state = tempfile::tempdir().unwrap();
        let shell = Process { pid: 7, start: 70 };
        record(state.path(), &place(), None, "s-old", at(RECORDED_AT)).unwrap();
        record(
            state.path(),
            &place(),
            Some(shell),
            "s-old",
            at(RECORDED_AT),
        )
        .unwrap();
        assert_eq!(
            recorded_place_and_shell(state.path()),
            Some((place(), Some(shell)))
        );
    }

    #[test]
    fn a_repeated_record_of_the_same_unused_session_keeps_its_time() {
        let state = tempfile::tempdir().unwrap();
        record(state.path(), &place(), None, "s-old", at(RECORDED_AT)).unwrap();
        write_handoff(state.path(), "2026-11-18T10:05:00Z");
        record(
            state.path(),
            &place(),
            None,
            "s-old",
            at("2026-11-18T10:10:00Z"),
        )
        .unwrap();
        assert_eq!(saved(state.path())["at"], "2026-11-18T10:00:00.000000000Z");
        assert!(
            resume(state.path(), &place(), &start("clear"))
                .unwrap()
                .is_some()
        );

        record(
            state.path(),
            &place(),
            None,
            "s-next",
            at("2026-11-18T10:10:00Z"),
        )
        .unwrap();
        assert_eq!(saved(state.path())["at"], "2026-11-18T10:10:00.000000000Z");
    }

    fn set_mtime(path: &Path, written: &str) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at(written))
            .unwrap();
    }

    #[test]
    fn a_named_shepherd_records_and_resumes_from_its_own_files() {
        let state = tempfile::tempdir().unwrap();
        let caelum = FileShepherd::named(state.path(), "shepherd-caelum");
        caelum
            .record(&place(), None, "s-old", at(RECORDED_AT))
            .unwrap();
        let handoff = state.path().join("handoffs/shepherd-caelum/handoff.md");
        fs::create_dir_all(handoff.parent().unwrap()).unwrap();
        fs::write(&handoff, "## State\n").unwrap();
        set_mtime(&handoff, "2026-11-18T10:05:00Z");

        let told = caelum
            .session_started(&place(), &start("clear"), &|s| s.to_string())
            .unwrap()
            .unwrap();

        assert!(state.path().join("shepherd-caelum.json").is_file());
        assert!(!state.path().join("shepherd.json").exists());
        assert_eq!(FileShepherd::new(state.path()).place(), None);
        let prev = state.path().join("handoffs/shepherd-caelum/prev.md");
        assert_eq!(fs::read_to_string(&prev).unwrap(), "## State\n");
        assert!(told.starts_with("You are the loopherd shepherd shepherd-caelum, resuming"));
        assert!(told.contains(&format!("read your handoff at {}", prev.display())));
    }

    #[test]
    fn the_default_shepherds_handoff_doesnt_resume_a_named_one() {
        let state = handed_off("2026-11-18T10:05:00Z");
        let caelum = FileShepherd::named(state.path(), "shepherd-caelum");
        caelum
            .record(&place(), None, "s-old", at(RECORDED_AT))
            .unwrap();

        let told = caelum
            .session_started(&place(), &start("clear"), &|s| s.to_string())
            .unwrap();

        assert_eq!(told, None);
        assert!(handoff_path(state.path()).is_file());
    }

    #[test]
    fn a_state_dir_from_before_named_shepherds_resumes_the_default_as_it_did() {
        let state = tempfile::tempdir().unwrap();
        let old = r#"{"pane": "w1:p1", "socket": "/run/herdr.sock",
            "process": {"pid": 30, "start": 300}, "session": "s-old",
            "at": "2026-11-18T10:00:00Z", "used": false}"#;
        fs::write(state.path().join("shepherd.json"), old).unwrap();
        let handoff = state.path().join("handoffs/shepherd/handoff.md");
        fs::create_dir_all(handoff.parent().unwrap()).unwrap();
        fs::write(&handoff, "## State\n").unwrap();
        set_mtime(&handoff, "2026-11-18T10:05:00Z");

        let told = resume(state.path(), &place(), &start("clear"))
            .unwrap()
            .unwrap();

        assert_eq!(recorded(state.path()), ["shepherd"]);
        let prev = state.path().join("handoffs/shepherd/prev.md");
        assert!(told.starts_with("You are the loopherd shepherd, resuming"));
        assert!(told.contains(&format!("read your handoff at {}", prev.display())));
    }

    #[test]
    fn the_recorded_shepherds_are_each_named_one_then_the_default() {
        let state = tempfile::tempdir().unwrap();
        for file in [
            "shepherd-wise.json",
            "ledger.json",
            "shepherd.json",
            "shepherd-caelum.json",
            "shepherd.json.lock",
            "shepherd-Not_A_Key!.json",
        ] {
            fs::write(state.path().join(file), "{}").unwrap();
        }

        assert_eq!(
            recorded(state.path()),
            ["shepherd-caelum", "shepherd-wise", "shepherd"]
        );
    }

    #[test]
    fn the_record_names_the_pane_socket_session_process_and_time() {
        let state = tempfile::tempdir().unwrap();
        let when = at(RECORDED_AT) + Duration::from_millis(250);
        record(state.path(), &place(), None, "s-old", when).unwrap();
        assert_eq!(
            saved(state.path()),
            serde_json::json!({
                "pane": "w1:p1",
                "socket": "/run/herdr.sock",
                "process": {"pid": 30, "start": 300},
                "session": "s-old",
                "at": "2026-11-18T10:00:00.250000000Z",
                "used": false,
            })
        );
    }

    #[test]
    fn a_record_that_isnt_json_or_names_another_pane_is_no_record() {
        let state = handed_off("2026-11-18T10:05:00Z");
        fs::write(record_path(state.path()), "not json").unwrap();
        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );

        let other = r#"{"pane": "w1:p2", "socket": "/run/herdr.sock"}"#;
        fs::write(record_path(state.path()), other).unwrap();
        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );
        assert!(handoff_path(state.path()).is_file());
    }

    #[test]
    fn a_broken_record_for_this_pane_and_socket_is_an_error_not_a_resume() {
        let state = handed_off("2026-11-18T10:05:00Z");
        let broken = r#"{"pane": "w1:p1", "socket": "/run/herdr.sock", "used": "no"}"#;
        fs::write(record_path(state.path()), broken).unwrap();
        assert!(resume(state.path(), &place(), &start("clear")).is_err());
        assert!(handoff_path(state.path()).is_file());
    }

    #[test]
    fn a_clear_of_another_session_in_the_same_claude_adds_nothing() {
        let state = handed_off("2026-11-18T10:05:00Z");
        let resumed = start_of("resume", "unrelated");
        assert_eq!(resume(state.path(), &place(), &resumed).unwrap(), None);

        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );
        assert!(handoff_path(state.path()).is_file());
        assert_eq!(saved(state.path())["used"], false);
    }

    #[test]
    fn a_clear_after_an_earlier_clear_moved_the_claude_on_adds_nothing() {
        let state = tempfile::tempdir().unwrap();
        record(state.path(), &place(), None, "s-old", at(RECORDED_AT)).unwrap();
        assert_eq!(
            resume(state.path(), &place(), &start_of("clear", "s-mid")).unwrap(),
            None
        );
        write_handoff(state.path(), "2026-11-18T10:05:00Z");

        assert_eq!(
            resume(state.path(), &place(), &start("clear")).unwrap(),
            None
        );
        assert_eq!(saved(state.path())["current"], "new");
    }

    #[test]
    fn returning_to_the_recorded_session_before_the_clear_resumes() {
        let state = handed_off("2026-11-18T10:05:00Z");
        resume(state.path(), &place(), &start_of("resume", "unrelated")).unwrap();
        resume(state.path(), &place(), &start_of("resume", "s-old")).unwrap();

        assert!(
            resume(state.path(), &place(), &start("clear"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_clear_of_a_session_the_recorded_one_continued_in_resumes() {
        let continued = |s: &str| match s {
            "s-old" => "s-cont".to_string(),
            other => other.to_string(),
        };
        let state = handed_off("2026-11-18T10:05:00Z");
        let shepherd = FileShepherd::new(state.path());
        shepherd
            .session_started(&place(), &start_of("resume", "s-cont"), &continued)
            .unwrap();

        let told = shepherd
            .session_started(&place(), &start("clear"), &continued)
            .unwrap();
        assert!(told.is_some());
    }
}
