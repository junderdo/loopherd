//! The one place a herd's state is read and written (D211, D221). Outside
//! this module the ledger, the shepherd record, handoffs, pauses, brief
//! locks, herd definitions and gate runs go through an [`Authority`], never their files.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::brief_lock::FileLocks;
use crate::gate_runs::{FileGates, GateRun};
use crate::handoff::{FileHandoffs, SetAside};
use crate::herd::FileHerds;
use crate::ledger::{FileLedger, Ledger, Only, Process};
use crate::pause::{FilePaused, Reading};
use crate::report::{FileMailboxes, Mailboxes};
use crate::shepherd_resume::{FileShepherd, NewResume, Place, Recorded};
use crate::watch::WatchLocks;

pub trait Authority {
    fn ledger(&self) -> &dyn Ledger;
    fn ledger_mut(&mut self) -> &mut dyn Ledger;
    fn shepherd(&self) -> &dyn ShepherdRecord;
    fn mailboxes(&self) -> &dyn Mailboxes;
    fn handoffs(&self) -> &dyn Handoffs;
    fn paused(&self) -> &dyn Paused;
    fn herds(&self) -> &dyn Herds;
    fn locks(&self) -> &dyn Locks;
    fn gates(&self) -> &dyn Gates;
}

/// Each herd's gate runs, which a lead's broker records and `stats` reads.
pub trait Gates: Sync {
    fn record(&self, herd: &str, run: &GateRun) -> Result<()>;
    /// `herd`'s runs, oldest first, and a warning for each one that couldn't
    /// be read. A herd that never gated has none.
    fn read(&self, herd: &str) -> (Vec<GateRun>, Vec<String>);
    /// Moves `old`'s runs to `new`, as `step` says; refuses when `new` has any.
    fn rename(&self, old: &str, _new: &str, _step: Step) -> Result<Vec<Moved>> {
        anyhow::bail!("this store can't rename {old}'s gate runs")
    }
    /// `herd`'s gate files there are, for a sweep; fails when one can't be checked.
    fn stored(&self, herd: &str) -> Result<Vec<Stored>>;
    /// Deletes one of [`stored`](Gates::stored)'s files.
    fn delete(&self, stored: &Stored) -> Result<()>;
}

/// Locks for mutual exclusion, each held while one command runs (D221, D238).
/// A held lock never expires, however long its holder runs. Liveness locks,
/// held for a process's life, stay host-local and aren't here.
pub trait Locks: Sync {
    /// The lock that keeps `feed`, `add` and `release` from filling a
    /// queue's slots at once; fails while another holds it past a second.
    fn feed(&self) -> Result<Held>;
    /// Whether a feed holds the feed lock, probed without waiting.
    fn feeding(&self) -> Result<bool>;
    /// The lock that runs one feed's after_merge commands at a time, waited
    /// for up to `bound`; fails naming the lock and its holder past that.
    fn after_merge(&self, bound: Duration) -> Result<Held>;
    /// The lock that runs one revive at a time, waited for up to `bound`
    /// with a line on stderr while it waits; fails past that. A revive holds
    /// it for its whole run, often minutes; losing it lets a second revive
    /// start a second copy of a member.
    fn revive(&self, bound: Duration) -> Result<Held>;
}

/// A [`Locks`] lock, released when dropped.
pub struct Held {
    _guard: Box<dyn Send>,
}

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Held")
    }
}

impl Held {
    pub fn new(guard: impl Send + 'static) -> Held {
        Held {
            _guard: Box::new(guard),
        }
    }
}

/// Each herd's definition, and the prompt files a definition names (D7).
pub trait Herds: Send + Sync {
    /// Every defined herd's name, sorted; none when nothing is defined.
    fn names(&self) -> Result<Vec<String>>;
    /// `herd`'s definition; fails, naming where it looked, when it can't be read.
    fn read(&self, herd: &str) -> Result<String>;
    /// The device hosting `herd` when it runs all of the herd's members, so
    /// none starts here; `None` where members may start on this machine.
    fn hosted_on(&self, _herd: &str) -> Option<&str> {
        None
    }
    /// Held while a member or lead of `herd` starts on this machine, until the
    /// ledger has it, so the machine doesn't stop following the herd
    /// meanwhile; fails when it no longer follows it.
    fn hold_start(&self, _herd: &str) -> Result<Held> {
        Ok(Held::new(()))
    }
    /// Whether `herd` has a definition; fails for a name that can't be a herd's.
    fn defines(&self, herd: &str) -> Result<bool>;
    /// Whether anything is where `herd`'s definition goes, without reading
    /// it; fails, naming where it looked, when that can't be told.
    fn present(&self, herd: &str) -> Result<bool>;
    /// Where `herd`'s definition is, as messages name it; fails for a name
    /// that can't be a herd's.
    fn location(&self, herd: &str) -> Result<PathBuf>;
    /// Where the definitions are, as messages name it.
    fn folder(&self) -> &Path;
    /// Where the prompt file a definition names as `file` is, as messages name it.
    fn prompt_location(&self, file: &Path) -> PathBuf;
    /// The prompt file a definition names as `file`, relative to the
    /// definitions unless absolute; the bare error, for the caller to name.
    fn read_prompt(&self, file: &Path) -> std::io::Result<String>;
    /// Applies `change` to `herd`'s definition under its lock, writing the
    /// new text whole or not at all; returns whether it wrote.
    fn update(&self, herd: &str, change: Change<'_>) -> Result<bool>;
    /// Applies `change` to the prompt file a definition names as `file`
    /// under its lock, writing the new text whole or not at all; returns
    /// whether it wrote.
    fn update_prompt(&self, file: &Path, change: Change<'_>) -> Result<bool>;
    /// Writes a new herd: each prompt file, then `definition` as `herd`'s,
    /// making any missing folder; refuses a file that exists, writing none.
    /// `check` runs first, under the lock every definition write takes, and
    /// its error refuses the herd.
    fn create(
        &self,
        herd: &str,
        definition: &str,
        prompts: &[(&Path, &str)],
        check: NewHerdCheck<'_>,
    ) -> Result<Created>;
    /// Writes `text` as a new prompt file `file`, refusing one that exists.
    fn create_prompt(&self, file: &Path, text: &str) -> Result<()>;
    /// Removes the prompt file `file` under its lock, refusing if it no
    /// longer reads as `written`.
    fn remove_prompt(&self, file: &Path, written: &str) -> Result<()>;
    /// Whether anything, even a dangling symlink, is at prompt file `file`.
    fn has_prompt(&self, file: &Path) -> bool;
    /// Whether prompt files `a` and `b` are one file.
    fn same_prompt(&self, a: &Path, b: &Path) -> bool;
    /// Copies a definition or prompt file aside, once per `backups`, before
    /// its first write.
    fn back_up(&self, file: Backed<'_>, backups: &mut Backups) -> Result<()>;
    /// The name init gives `herd`'s `prompt` file, as its definition names it.
    fn prompt_name(&self, herd: &str, prompt: HerdPrompt) -> String;
    /// `herd`'s definition, itself and not a symlink's target, if anything
    /// is there, for `herd remove`'s sweep; fails for a name that can't be a herd's.
    fn stored(&self, herd: &str) -> Result<Option<Stored>>;
    /// The prompt files `herd`'s lead and templates name, each once, that go
    /// with it: regular files among the definitions that no other definition
    /// names; `Err` says why one is kept. `home` expands a leading `~`.
    fn own_prompts(&self, herd: &str, home: &Path) -> Vec<Result<Stored, String>>;
    /// Deletes a definition or prompt file [`Herds::stored`] or
    /// [`Herds::own_prompts`] gave; refuses one that neither sits in nor
    /// resolves to a file under the definitions' folder.
    fn delete(&self, stored: &Stored) -> Result<()>;
    /// Readies `old`'s definition to become `new`'s, and each prompt file
    /// [`Herds::own_prompts`] gives whose name starts with `old` one of
    /// `new`'s, holding every lock that takes, or takes up the same rename
    /// where it was interrupted. Refuses when `old` has no definition, when
    /// anything is where one goes, or while another rename is unfinished.
    /// Changes nothing. `home` expands a leading `~`.
    fn renaming(&self, old: &str, _new: &str, _home: &Path) -> Result<Box<dyn Renaming + '_>> {
        anyhow::bail!("this store can't rename {old}")
    }

    /// The name an interrupted rename was giving `old`, while running that
    /// rename again still has work to do here.
    fn unfinished_rename(&self, _old: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

/// A herd's rename as [`Herds::renaming`] readied it, holding the
/// definitions' locks until dropped.
pub trait Renaming {
    /// Whether an earlier run of this rename was interrupted.
    fn resumed(&self) -> bool;
    /// Records that the rename has begun, so a run after an interruption resumes it.
    fn begin(&mut self) -> Result<()>;
    /// Moves the prompt files, then the definition, and makes the
    /// definition's references to them follow. Returns what it moved.
    fn apply(&mut self) -> Result<Vec<Moved>>;
    /// Puts back what [`Renaming::apply`] did, all or part.
    fn undo(&mut self) -> Result<()>;
    /// Forgets that the rename began, once all of it is done or undone.
    fn finish(&mut self) -> Result<()>;
    /// The prompt files renamed, where they go.
    fn prompts(&self) -> Vec<PathBuf>;
    /// Why each prompt file named for the herd kept its name.
    fn kept(&self) -> &[String];
}

/// A prompt file init writes for a new herd.
#[derive(Debug, Clone, Copy)]
pub enum HerdPrompt {
    Lead,
    Grill,
    GrillBatch,
}

/// What a [`Herds::create`] wrote, files and folders, which [`Created::undo`] takes away.
pub struct Created(Box<dyn FnOnce() + Send>);

impl Created {
    pub fn new(undo: impl FnOnce() + Send + 'static) -> Self {
        Created(Box::new(undo))
    }

    pub fn undo(self) {
        (self.0)()
    }
}

/// A file [`Herds::back_up`] copies.
pub enum Backed<'a> {
    Definition(&'a str),
    Prompt(&'a Path),
}

/// The copies one run has taken, each stamped with its `now`.
pub struct Backups {
    now: SystemTime,
    taken: std::collections::BTreeSet<OsString>,
}

impl Backups {
    pub fn new(now: SystemTime) -> Self {
        Backups {
            now,
            taken: Default::default(),
        }
    }

    /// Runs `copy` with this run's `now` unless a copy of `key`, however the
    /// store tells files apart, already succeeded in this run.
    pub fn once(
        &mut self,
        key: impl Into<OsString>,
        copy: impl FnOnce(SystemTime) -> Result<()>,
    ) -> Result<()> {
        let key = key.into();
        if self.taken.contains(&key) {
            return Ok(());
        }
        copy(self.now)?;
        self.taken.insert(key);
        Ok(())
    }
}

/// A rewrite of one herd definition: given its text and where it is, as
/// messages name it, the new text, or `None` to leave it.
pub type Change<'a> = Box<dyn FnOnce(&str, &Path) -> Result<Option<String>> + 'a>;

/// What must hold among the other definitions for a new herd to be written.
pub type NewHerdCheck<'a> = &'a dyn Fn() -> Result<()>;

/// A [`Herds`] read when the environment names no config dir.
#[derive(Debug)]
pub struct NoConfigDir;

impl std::fmt::Display for NoConfigDir {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        crate::dirs::Unset::Config.fmt(f)
    }
}

impl std::error::Error for NoConfigDir {}

/// Each agent's handoff. The agent writes it itself, to the path
/// `handoff::path` gives under [`EmbeddedAuthority::local_paths`].
///
/// The paths [`find`](Handoffs::find) and [`set_aside`](Handoffs::set_aside)
/// give are on this machine, like `local_paths`', so they may be handed to an agent.
pub trait Handoffs: Sync {
    /// `name`'s handoff waiting to be read, if any.
    fn find(&self, name: &str) -> Option<PathBuf>;
    /// When `handoff`, as [`find`](Handoffs::find) gave it, was written; `None` once it's gone.
    fn written_at(&self, handoff: &Path) -> Result<Option<SystemTime>>;
    /// Why [`find`](Handoffs::find) gave nothing for `name`, and what to do about it.
    fn missing(&self, name: &str) -> String;
    /// Why [`find`](Handoffs::find) gives nothing for `name` when it skips a
    /// handoff as already read, and what to do about it.
    fn skipped(&self, name: &str) -> Option<String>;
    /// Moves `handoff`, as [`find`](Handoffs::find) gave it, to where a read
    /// handoff goes, so no later restart reuses it.
    fn set_aside(&self, name: &str, handoff: &Path) -> Result<SetAside>;
    /// Moves a handoff [`set_aside`](Handoffs::set_aside) put at `prev` back
    /// to `handoff`, where [`find`](Handoffs::find) had it.
    fn restore(&self, prev: &Path, handoff: &Path) -> Result<()>;
    /// `name`'s handoff files there are, read or not and in either layout,
    /// for a sweep; fails when one can't be checked.
    fn stored(&self, name: &str) -> Result<Vec<Stored>>;
    /// Deletes one of [`stored`](Handoffs::stored)'s files.
    fn delete(&self, stored: &Stored) -> Result<()>;
    /// Refuses when the handoffs' folder, or any of `names`' own, is a symlink.
    fn refuse_links(&self, names: &[String]) -> Result<()>;
    /// Removes `name`'s own folder once empty; with `dry_run`, only says it would.
    fn remove_dir(&self, name: &str, dry_run: bool) -> Result<Emptied>;
    /// Moves `from`'s handoffs, read or not, to `to`, as `step` says; refuses
    /// when `to` has any.
    fn rename(&self, from: &str, _to: &str, _step: Step) -> Result<Vec<Moved>> {
        anyhow::bail!("this store can't rename {from}'s handoffs")
    }
}

/// A record a rename moved, shown as where it was and is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub from: PathBuf,
    pub to: PathBuf,
}

impl std::fmt::Display for Moved {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} to {}", self.from.display(), self.to.display())
    }
}

/// Which half of a rename a store is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Move nothing; refuse when anything is where a record goes.
    Check,
    /// Move what is still to move. What only its new place holds was moved
    /// by a rename interrupted since, whose own check found that place empty.
    Move,
}

/// Moves each file or folder there is from the first path of its pair to
/// the second, all or none, as `step` says. Refuses, moving none, when both
/// are there.
pub fn move_all(pairs: &[(PathBuf, PathBuf)], step: Step) -> Result<Vec<Moved>> {
    let mut there = vec![];
    for (from, to) in pairs {
        let here = Stored::at(from)?.is_some();
        if (here || step == Step::Check) && Stored::at(to)?.is_some() {
            anyhow::bail!("refused: {} already exists", to.display());
        }
        if here {
            let (from, to) = (from.clone(), to.clone());
            there.push(Moved { from, to });
        }
    }
    if step == Step::Check {
        return Ok(there);
    }
    for (done, moved) in there.iter().enumerate() {
        if let Err(e) = std::fs::rename(&moved.from, &moved.to) {
            let e = anyhow::Error::new(e).context(format!("move {moved}"));
            return Err(match move_back(&there[..done]) {
                Ok(()) => e,
                Err(left) => e.context(format!("{left:#}")),
            });
        }
    }
    Ok(there)
}

/// Undoes [`move_all`], last first; tries each, then fails naming those left.
pub fn move_back(moved: &[Moved]) -> Result<()> {
    let mut left = vec![];
    for moved in moved.iter().rev() {
        if let Err(e) = std::fs::rename(&moved.to, &moved.from) {
            left.push(format!("{} not moved back: {e}", moved.to.display()));
        }
    }
    match left.is_empty() {
        true => Ok(()),
        false => anyhow::bail!(left.join("; ")),
    }
}

/// A record a sweep deletes, shown as where it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored(PathBuf);

impl Stored {
    /// What is at `path`, itself and not a symlink's target, if anything.
    pub fn at(path: &Path) -> Result<Option<Stored>> {
        match path.symlink_metadata() {
            Ok(_) => Ok(Some(Stored(path.to_path_buf()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
        }
    }

    /// Deletes the file, as a file store's [`Handoffs::delete`] or
    /// [`Paused::delete`] does; refuses one that isn't under `root`.
    pub fn delete_file(&self, root: &Path) -> Result<()> {
        let inside = self.0.strip_prefix(root).is_ok_and(|rest| {
            rest.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        });
        if !inside {
            anyhow::bail!("refused: {self} isn't under {}", root.display());
        }
        std::fs::remove_file(&self.0).with_context(|| format!("remove {self}"))
    }

    /// Whether this is what is at `path`.
    pub fn is_at(&self, path: &Path) -> bool {
        self.0 == path
    }

    /// Whether the file is still there, itself and not a symlink's target.
    pub fn exists(&self) -> Result<bool> {
        Ok(Stored::at(&self.0)?.is_some())
    }

    /// Deletes the file, as a file store's [`Herds::delete`] does; refuses
    /// one that neither is in a folder under `root` nor resolves to a file there.
    pub fn delete_resolved(&self, root: &Path) -> Result<()> {
        let root = root
            .canonicalize()
            .with_context(|| format!("read {}", root.display()))?;
        let folder = self.0.parent().and_then(|d| d.canonicalize().ok());
        let entry = folder.zip(self.0.file_name()).map(|(d, n)| d.join(n));
        let inside = [entry, self.0.canonicalize().ok()]
            .into_iter()
            .flatten()
            .any(|p| p.starts_with(&root));
        if !inside {
            anyhow::bail!("refused: {self} isn't under {}", root.display());
        }
        std::fs::remove_file(&self.0).with_context(|| format!("remove {self}"))
    }
}

impl std::fmt::Display for Stored {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

/// What [`Handoffs::remove_dir`] did with a folder, named as it shows.
#[derive(Debug, PartialEq, Eq)]
pub enum Emptied {
    Absent,
    Removed(String),
    KeptNotEmpty(String),
}

/// The herds paused, whose `feed` spawns no new workers (D23).
pub trait Paused: Sync {
    /// `herd`'s pause; a name that can't be a herd's is never paused.
    fn read(&self, herd: &str) -> Reading;
    /// Every pause by herd name; fails when they can't be listed.
    fn all(&self) -> Result<Vec<(String, Reading)>>;
    /// Records `herd` paused since `since`, RFC 3339, replacing any pause.
    fn write(&self, herd: &str, since: &str, reason: Option<&str>) -> Result<()>;
    /// Lifts `herd`'s pause; false when it had none.
    fn remove(&self, herd: &str) -> Result<bool>;
    /// Pauses `new` as `old` is, readable or not, if it is, leaving `old`
    /// paused, for a rename to lift once no herd is `old`. With
    /// [`Step::Check`], only refuses when `new` is paused.
    fn copy(&self, old: &str, _new: &str, _step: Step) -> Result<Option<Moved>> {
        anyhow::bail!("this store can't copy {old}'s pause")
    }
    /// `herd`'s pause for a sweep, readable or not; fails when it can't be checked.
    fn stored(&self, herd: &str) -> Result<Option<Stored>>;
    /// Deletes what [`stored`](Paused::stored) gave.
    fn delete(&self, stored: &Stored) -> Result<()>;
}

/// Where the shepherd's Claude last ran, and the handoff it resumes from.
/// `Sync`, as a broker's lanes share it.
pub trait ShepherdRecord: Sync {
    /// The shepherd the record is of: `shepherd` or `shepherd-<name>`.
    fn name(&self) -> &str;
    /// The record of each named shepherd kept beside this one.
    fn named(&self) -> Vec<Box<dyn ShepherdRecord>>;
    /// Shepherd `name`'s record, kept beside this one.
    fn of(&self, name: &str) -> Box<dyn ShepherdRecord>;
    /// Removes the record, once its pane's session has taken another name.
    fn forget(&self) -> Result<()>;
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
    /// The last record's place and the shell its pane ran, used or not;
    /// fails when there is a record that can't be read.
    fn recorded_place(&self) -> Result<Option<(Place, Option<Process>)>>;
    /// [`Self::recorded_place`], a record that can't be read being none.
    fn place(&self) -> Option<(Place, Option<Process>)> {
        self.recorded_place().ok().flatten()
    }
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

/// The state files on this machine, under `$XDG_STATE_HOME/loopherd`, and
/// the herd definitions, under loopherd's config dir.
#[derive(Clone)]
pub struct EmbeddedAuthority {
    config: Option<PathBuf>,
    ledger: FileLedger,
    shepherd: FileShepherd,
    mailboxes: FileMailboxes,
    handoffs: FileHandoffs,
    paused: Arc<dyn Paused + Send>,
    herds: Arc<dyn Herds>,
    /// The herd definitions' folder on this machine.
    definitions: Option<PathBuf>,
    locks: Arc<FileLocks>,
    gates: Arc<dyn Gates + Send>,
}

impl EmbeddedAuthority {
    pub fn from_env() -> Result<Self> {
        let config = crate::herd::config_dir_from_env();
        Ok(Self::new(&state_dir_from_env()?, config.as_deref()))
    }

    /// The state files in `state` and the herd definitions in `config`; with
    /// no `config`, every herd read fails with [`NoConfigDir`].
    pub fn new(state: &Path, config: Option<&Path>) -> Self {
        let herds = match config {
            Some(config) => FileHerds::new(config),
            None => FileHerds::unplaced(),
        };
        EmbeddedAuthority {
            config: config.map(Path::to_path_buf),
            ledger: FileLedger::hosted(state.join("ledger.json"), crate::serve::host_label(config)),
            shepherd: FileShepherd::new(state),
            mailboxes: FileMailboxes::in_state(state),
            handoffs: FileHandoffs::new(state),
            paused: Arc::new(FilePaused::new(&crate::pause::dir_in(state))),
            definitions: herds.local_dir().map(Path::to_path_buf),
            herds: Arc::new(herds),
            locks: Arc::new(FileLocks::new(state)),
            gates: Arc::new(FileGates::new(state)),
        }
    }

    /// The host of this machine's own members of an authority's herds: their
    /// records, mailboxes, marks, handoffs and locks are the files in `state`
    /// as on any machine, and the rest is `fold`'s.
    pub fn hosting(state: &Path, config: &Path, fold: crate::joined::Fold) -> Self {
        let label = crate::serve::host_label(Some(config)).unwrap_or_default();
        EmbeddedAuthority {
            ledger: FileLedger::beside(state.join("ledger.json"), label, fold.members),
            paused: fold.paused,
            herds: fold.herds,
            gates: fold.gates,
            ..Self::new(state, Some(config))
        }
    }

    /// Both roots in one temp dir, laid out as `Paths::under` lays them.
    #[cfg(test)]
    pub fn at(root: &Path) -> Self {
        Self::new(root, Some(root))
    }

    /// The herd definitions, for a [`crate::herd::Paths`] to carry.
    pub fn shared_herds(&self) -> Arc<dyn Herds> {
        self.herds.clone()
    }

    /// The brief locks, for a request that owns what it runs with.
    pub fn shared_locks(&self) -> Arc<dyn Locks + Send> {
        self.locks.clone()
    }

    /// The handoffs, for a request that owns what it runs with.
    pub fn shared_handoffs(&self) -> Arc<dyn Handoffs + Send> {
        Arc::new(self.handoffs.clone())
    }

    /// This authority as shepherd `name` sees it: its own record and handoff.
    pub fn as_shepherd(&self, name: &str) -> Self {
        let state = self.shepherd.state();
        EmbeddedAuthority {
            shepherd: FileShepherd::named(state, name),
            ..self.clone()
        }
    }

    /// This authority showing only this machine's own members.
    pub fn with_own_members(&self) -> Self {
        EmbeddedAuthority {
            ledger: self.ledger.own(),
            ..self.clone()
        }
    }

    /// These stores on a machine that joined an authority, `place` telling its private herds.
    pub fn joined_at(&self, place: &crate::joined::Place) -> Self {
        EmbeddedAuthority {
            ledger: self.ledger.joined_at(place.clone()),
            ..self.clone()
        }
    }

    /// This machine's stores giving only its own herds and their members, as
    /// [`crate::joined::Place::is_own`] tells them, for a listing.
    pub fn private_only(&self, place: &crate::joined::Place) -> Self {
        let herds = match &self.config {
            Some(config) => Arc::new(FileHerds::private(config, place.clone())),
            None => self.herds.clone(),
        };
        EmbeddedAuthority {
            ledger: self.ledger.only(Only::Private(place.clone())),
            herds,
            ..self.clone()
        }
    }

    /// This authority without the records of this machine's private herds' members.
    pub fn followed_only(&self, place: &crate::joined::Place) -> Self {
        EmbeddedAuthority {
            ledger: self.ledger.only(Only::Followed(place.clone())),
            ..self.clone()
        }
    }

    /// [`Self::as_shepherd`] for each shepherd with a record, in
    /// [`crate::shepherd_resume::recorded`]'s order.
    pub fn recorded_shepherds(&self) -> Vec<Self> {
        let names = crate::shepherd_resume::recorded(self.shepherd.state());
        names.iter().map(|name| self.as_shepherd(name)).collect()
    }

    /// The watches' liveness locks, kept on this host beside the mailboxes.
    pub fn watch_locks(&self) -> WatchLocks {
        WatchLocks::in_state(self.local_paths().state)
    }

    /// The paths on this machine, for a path printed, deleted or handed to
    /// another process, such as a written handoff or the view's split pane,
    /// or kept on this host, such as a liveness lock or a sandbox rule. A
    /// test caps its callers.
    pub fn local_paths(&self) -> LocalPaths<'_> {
        LocalPaths {
            state: self.shepherd.state(),
            config: self.config.as_deref(),
            definitions: self.definitions.as_deref(),
        }
    }
}

/// [`EmbeddedAuthority::local_paths`]' roots.
#[derive(Debug, Clone, Copy)]
pub struct LocalPaths<'a> {
    /// The state dir.
    pub state: &'a Path,
    /// loopherd's config dir, holding `config.toml`; `None` with none set.
    pub config: Option<&'a Path>,
    /// The herd definitions' folder, which a sandboxed lead may read; `None`
    /// with no config dir.
    pub definitions: Option<&'a Path>,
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

    fn mailboxes(&self) -> &dyn Mailboxes {
        &self.mailboxes
    }

    fn handoffs(&self) -> &dyn Handoffs {
        &self.handoffs
    }

    fn paused(&self) -> &dyn Paused {
        &*self.paused
    }

    fn herds(&self) -> &dyn Herds {
        &*self.herds
    }

    fn locks(&self) -> &dyn Locks {
        &*self.locks
    }

    fn gates(&self) -> &dyn Gates {
        &*self.gates
    }
}

/// A test's ledger, the in-memory one by default, an in-memory shepherd
/// record and handoffs that never see a handoff, so nothing resumes, pauses,
/// in memory unless a test gives a temp dir's, mailboxes in a temp dir of its
/// own, no herds, and gate runs in memory.
#[cfg(test)]
#[derive(Clone)]
pub struct MemAuthority<L = crate::ledger::MemLedger> {
    pub ledger: L,
    pub shepherd: std::sync::Arc<MemShepherd>,
    pub mailboxes: FileMailboxes,
    _reports: std::sync::Arc<tempfile::TempDir>,
    pub paused: std::sync::Arc<dyn Paused + Send>,
    pub herds: Arc<dyn Herds>,
    pub locks: std::sync::Arc<MemLocks>,
    pub gates: std::sync::Arc<MemGates>,
}

#[cfg(test)]
impl<L: Ledger> MemAuthority<L> {
    pub fn new(ledger: L) -> Self {
        let reports = tempfile::tempdir().unwrap();
        MemAuthority {
            ledger,
            shepherd: Default::default(),
            mailboxes: FileMailboxes::at(reports.path()),
            _reports: std::sync::Arc::new(reports),
            paused: std::sync::Arc::new(MemPaused::default()),
            herds: Arc::new(NoHerds),
            locks: Default::default(),
            gates: Default::default(),
        }
    }

    /// With the herd definitions in the config dir `config`.
    pub fn herds_in(self, config: &Path) -> Self {
        MemAuthority {
            herds: Arc::new(FileHerds::new(config)),
            ..self
        }
    }

    /// With the pause files in `dir`.
    pub fn paused_in(self, dir: &Path) -> Self {
        MemAuthority {
            paused: std::sync::Arc::new(FilePaused::new(dir)),
            ..self
        }
    }
}

#[cfg(test)]
impl<L> MemAuthority<L> {
    /// Keeps the mailboxes in `dir`, which the test owns.
    pub fn with_mailboxes(mut self, dir: &Path) -> Self {
        self.mailboxes = FileMailboxes::at(dir);
        self
    }
}

#[cfg(test)]
impl<L: Ledger + Default> Default for MemAuthority<L> {
    fn default() -> Self {
        MemAuthority::new(L::default())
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

    fn mailboxes(&self) -> &dyn Mailboxes {
        &self.mailboxes
    }

    fn handoffs(&self) -> &dyn Handoffs {
        &NoHandoffs
    }

    fn paused(&self) -> &dyn Paused {
        &*self.paused
    }

    fn herds(&self) -> &dyn Herds {
        &*self.herds
    }

    fn locks(&self) -> &dyn Locks {
        &*self.locks
    }

    fn gates(&self) -> &dyn Gates {
        &*self.gates
    }
}

/// Gate runs by herd, in memory; a sweep sees each herd's runs as one record named for the herd.
#[cfg(test)]
#[derive(Default)]
pub struct MemGates(std::sync::Mutex<std::collections::BTreeMap<String, Vec<GateRun>>>);

#[cfg(test)]
impl Gates for MemGates {
    fn record(&self, herd: &str, run: &GateRun) -> Result<()> {
        let mut runs = self.0.lock().unwrap();
        runs.entry(herd.to_string()).or_default().push(run.clone());
        Ok(())
    }

    fn read(&self, herd: &str) -> (Vec<GateRun>, Vec<String>) {
        let runs = self.0.lock().unwrap().get(herd).cloned();
        (runs.unwrap_or_default(), vec![])
    }

    fn stored(&self, herd: &str) -> Result<Vec<Stored>> {
        let gated = self.0.lock().unwrap().contains_key(herd);
        Ok(gated
            .then(|| Stored(PathBuf::from(herd)))
            .into_iter()
            .collect())
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        let herd = stored.0.to_string_lossy();
        match self.0.lock().unwrap().remove(&*herd) {
            Some(_) => Ok(()),
            None => anyhow::bail!("{herd} has no gate runs"),
        }
    }
}

/// Brief locks held in memory, shared by the clones of one [`MemLocks`].
#[cfg(test)]
#[derive(Default)]
pub struct MemLocks(std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<&'static str>>>);

#[cfg(test)]
impl MemLocks {
    fn take(&self, name: &'static str, bound: Duration) -> Option<Held> {
        let given_up = std::time::Instant::now() + bound;
        loop {
            if self.0.lock().unwrap().insert(name) {
                let held = MemHeld(self.0.clone(), name);
                return Some(Held::new(held));
            }
            if std::time::Instant::now() >= given_up {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
pub struct NoHerds;

#[cfg(test)]
impl Herds for NoHerds {
    fn names(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    fn read(&self, herd: &str) -> Result<String> {
        anyhow::bail!("no herd {herd}")
    }

    fn defines(&self, herd: &str) -> Result<bool> {
        self.location(herd).map(|_| false)
    }

    fn present(&self, herd: &str) -> Result<bool> {
        self.location(herd).map(|_| false)
    }

    fn location(&self, herd: &str) -> Result<PathBuf> {
        if !crate::herd::is_name(herd) {
            anyhow::bail!("{herd:?} is not a herd name");
        }
        Ok(PathBuf::from(herd))
    }

    fn folder(&self) -> &Path {
        Path::new("")
    }

    fn prompt_location(&self, file: &Path) -> PathBuf {
        file.to_path_buf()
    }

    fn read_prompt(&self, file: &Path) -> std::io::Result<String> {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no prompt file {}", file.display()),
        ))
    }

    fn update(&self, herd: &str, _: Change<'_>) -> Result<bool> {
        self.read(herd).map(|_| false)
    }

    fn update_prompt(&self, file: &Path, _: Change<'_>) -> Result<bool> {
        Err(self.read_prompt(file).unwrap_err().into())
    }

    fn create(
        &self,
        herd: &str,
        _: &str,
        _: &[(&Path, &str)],
        _: NewHerdCheck<'_>,
    ) -> Result<Created> {
        anyhow::bail!("no herds to write {herd}")
    }

    fn create_prompt(&self, file: &Path, _: &str) -> Result<()> {
        anyhow::bail!("no herds to write {}", file.display())
    }

    fn remove_prompt(&self, file: &Path, _: &str) -> Result<()> {
        Err(self.read_prompt(file).unwrap_err().into())
    }

    fn has_prompt(&self, _: &Path) -> bool {
        false
    }

    fn same_prompt(&self, a: &Path, b: &Path) -> bool {
        a == b
    }

    fn back_up(&self, file: Backed<'_>, _: &mut Backups) -> Result<()> {
        match file {
            Backed::Definition(herd) => self.read(herd).map(drop),
            Backed::Prompt(file) => Err(self.read_prompt(file).unwrap_err().into()),
        }
    }

    fn prompt_name(&self, herd: &str, prompt: HerdPrompt) -> String {
        crate::herd::FileHerds::unplaced().prompt_name(herd, prompt)
    }

    fn stored(&self, herd: &str) -> Result<Option<Stored>> {
        self.location(herd).map(|_| None)
    }

    fn own_prompts(&self, _: &str, _: &Path) -> Vec<Result<Stored, String>> {
        vec![]
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        anyhow::bail!("refused: no herds hold {stored}")
    }
}

#[cfg(test)]
struct MemHeld(
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<&'static str>>>,
    &'static str,
);

#[cfg(test)]
impl Drop for MemHeld {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(self.1);
    }
}

#[cfg(test)]
impl Locks for MemLocks {
    fn feed(&self) -> Result<Held> {
        self.take("feed", crate::brief_lock::FEED_GRACE)
            .context(crate::brief_lock::FEED_RUNNING)
    }

    fn feeding(&self) -> Result<bool> {
        Ok(self.0.lock().unwrap().contains("feed"))
    }

    fn after_merge(&self, bound: Duration) -> Result<Held> {
        self.take("after-merge", bound).with_context(|| {
            format!(
                "after_merge held past {}",
                humantime::format_duration(bound)
            )
        })
    }

    fn revive(&self, bound: Duration) -> Result<Held> {
        self.take("revive", bound).with_context(|| {
            format!(
                "another revive is still running after {}; retry once it ends",
                humantime::format_duration(bound)
            )
        })
    }
}

#[cfg(test)]
pub struct NoHandoffs;

#[cfg(test)]
impl Handoffs for NoHandoffs {
    fn find(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn written_at(&self, _: &Path) -> Result<Option<SystemTime>> {
        Ok(None)
    }

    fn missing(&self, name: &str) -> String {
        format!("{name} has no handoff")
    }

    fn skipped(&self, _: &str) -> Option<String> {
        None
    }

    fn set_aside(&self, name: &str, _: &Path) -> Result<SetAside> {
        anyhow::bail!("{name} has no handoff to set aside")
    }

    fn restore(&self, prev: &Path, _: &Path) -> Result<()> {
        anyhow::bail!("no handoff {} to restore", prev.display())
    }

    fn stored(&self, _: &str) -> Result<Vec<Stored>> {
        Ok(vec![])
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        anyhow::bail!("no handoff {stored} to delete")
    }

    fn refuse_links(&self, _: &[String]) -> Result<()> {
        Ok(())
    }

    fn remove_dir(&self, _: &str, _: bool) -> Result<Emptied> {
        Ok(Emptied::Absent)
    }
}

/// No herd is ever paused, for a test's `const` request.
#[cfg(test)]
pub struct Unpaused;

#[cfg(test)]
impl Paused for Unpaused {
    fn read(&self, _: &str) -> Reading {
        Reading::Unpaused
    }

    fn all(&self) -> Result<Vec<(String, Reading)>> {
        Ok(vec![])
    }

    fn write(&self, herd: &str, _: &str, _: Option<&str>) -> Result<()> {
        anyhow::bail!("{herd} can't be paused here")
    }

    fn remove(&self, _: &str) -> Result<bool> {
        Ok(false)
    }

    fn stored(&self, _: &str) -> Result<Option<Stored>> {
        Ok(None)
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        anyhow::bail!("no pause {stored} to delete")
    }
}

/// Every lock free, for a test's `const` request.
#[cfg(test)]
pub struct FreeLocks;

#[cfg(test)]
impl Locks for FreeLocks {
    fn feed(&self) -> Result<Held> {
        Ok(Held::new(()))
    }

    fn feeding(&self) -> Result<bool> {
        Ok(false)
    }

    fn after_merge(&self, _: Duration) -> Result<Held> {
        Ok(Held::new(()))
    }

    fn revive(&self, _: Duration) -> Result<Held> {
        Ok(Held::new(()))
    }
}

/// Pauses by herd: each one's `since` and reason.
#[cfg(test)]
#[derive(Default)]
pub struct MemPaused(std::sync::Mutex<std::collections::BTreeMap<String, crate::pause::Pause>>);

#[cfg(test)]
impl Paused for MemPaused {
    fn read(&self, herd: &str) -> Reading {
        match self.0.lock().unwrap().get(herd) {
            Some(pause) => Reading::Paused(pause.clone()),
            None => Reading::Unpaused,
        }
    }

    fn all(&self) -> Result<Vec<(String, Reading)>> {
        let pauses = self.0.lock().unwrap();
        let reading = |(herd, pause): (&String, &crate::pause::Pause)| {
            (herd.clone(), Reading::Paused(pause.clone()))
        };
        Ok(pauses.iter().map(reading).collect())
    }

    fn write(&self, herd: &str, since: &str, reason: Option<&str>) -> Result<()> {
        crate::pause::refuse_non_herd(herd)?;
        let pause = crate::pause::Pause {
            since: Some(since.into()),
            reason: reason.map(String::from),
        };
        self.0.lock().unwrap().insert(herd.into(), pause);
        Ok(())
    }

    fn remove(&self, herd: &str) -> Result<bool> {
        crate::pause::refuse_non_herd(herd)?;
        Ok(self.0.lock().unwrap().remove(herd).is_some())
    }

    fn stored(&self, herd: &str) -> Result<Option<Stored>> {
        let paused = self.0.lock().unwrap().contains_key(herd);
        Ok(paused.then(|| Stored(PathBuf::from(herd))))
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        let herd = stored.0.to_string_lossy();
        match self.remove(&herd)? {
            true => Ok(()),
            false => anyhow::bail!("{herd} is not paused"),
        }
    }
}

#[cfg(test)]
/// The default shepherd's record, or the named one's `of` gives.
#[derive(Default)]
pub struct MemShepherd(std::sync::Mutex<Option<MemRecord>>, Option<String>);

#[cfg(test)]
struct MemRecord {
    place: Place,
    shell: Option<Process>,
    at: SystemTime,
    used: bool,
    restart: crate::shepherd_resume::Restart,
}

#[cfg(test)]
impl ShepherdRecord for MemShepherd {
    fn name(&self) -> &str {
        self.1.as_deref().unwrap_or(crate::context::SHEPHERD)
    }

    fn named(&self) -> Vec<Box<dyn ShepherdRecord>> {
        vec![]
    }

    /// A fresh record of `name`: this double keeps only the default's.
    fn of(&self, name: &str) -> Box<dyn ShepherdRecord> {
        Box::new(MemShepherd(Default::default(), Some(name.into())))
    }

    fn forget(&self) -> Result<()> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }

    fn record(&self, place: &Place, shell: Option<Process>, _: &str, at: SystemTime) -> Result<()> {
        *self.0.lock().unwrap() = Some(MemRecord {
            place: place.clone(),
            shell,
            at,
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
            at: Some(record.at),
            used: record.used,
            handoff_written: false,
            handoff_skipped: None,
            restart: record.restart.clone(),
        };
        change(&mut recorded);
        record.restart = recorded.restart;
        Ok(true)
    }

    fn recorded_place(&self) -> Result<Option<(Place, Option<Process>)>> {
        let record = self.0.lock().unwrap();
        Ok(record.as_ref().map(|r| (r.place.clone(), r.shell)))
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

pub fn state_dir_from_env() -> Result<PathBuf> {
    crate::dirs::state(crate::dirs::env).context(crate::dirs::Unset::State)
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use crate::ledger::AgentRecord;
    use crate::report::{Body, Entry};

    #[test]
    fn backups_copy_each_key_once_and_only_count_a_copy_that_succeeded() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(60);
        let mut backups = Backups::new(now);
        let mut copies = Vec::new();
        let failed = backups.once("lead", |at| {
            copies.push(("lead", at));
            anyhow::bail!("disk full")
        });
        assert!(failed.is_err());
        for key in ["lead", "lead", "grill"] {
            backups
                .once(key, |at| {
                    copies.push((key, at));
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(copies, [("lead", now), ("lead", now), ("grill", now)]);
    }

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
    fn a_new_herd_is_written_whole_into_the_config_dir_and_undone_to_its_lock() {
        let (state, config) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let config = config.path().join("loopherd");
        let authority = EmbeddedAuthority::new(state.path(), Some(&config));

        let created = authority
            .herds()
            .create(
                "h",
                "[queue]\n",
                &[(Path::new("h-lead.md"), "lead\n")],
                &|| Ok(()),
            )
            .unwrap();

        let herds = config.join("herds");
        assert_eq!(
            fs::read_to_string(herds.join("h.toml")).unwrap(),
            "[queue]\n"
        );
        assert_eq!(
            fs::read_to_string(herds.join("h-lead.md")).unwrap(),
            "lead\n"
        );
        created.undo();
        let left: Vec<_> = fs::read_dir(&herds)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [".herds.lock"]);
    }

    #[test]
    fn a_new_herd_whose_file_exists_is_refused_leaving_nothing_new() {
        let (state, config) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let herds = config.path().join("herds");
        fs::create_dir(&herds).unwrap();
        fs::write(herds.join("h.toml"), "mine\n").unwrap();
        let authority = EmbeddedAuthority::new(state.path(), Some(config.path()));

        let refused = authority.herds().create(
            "h",
            "[queue]\n",
            &[(Path::new("h-lead.md"), "lead\n")],
            &|| Ok(()),
        );

        let message = refused.err().unwrap().to_string();
        assert_eq!(message, format!("write {}", herds.join("h.toml").display()));
        assert_eq!(fs::read_to_string(herds.join("h.toml")).unwrap(), "mine\n");
        assert!(!herds.join("h-lead.md").exists());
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

    fn note(at: &str, text: &str) -> Entry {
        let at = humantime::parse_rfc3339(at).unwrap();
        Entry::new(at, Body::Note { text: text.into() })
    }

    #[test]
    fn the_watch_locks_are_under_reports_in_the_state_dir() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());

        let lock = authority.watch_locks().lead("lead-prs");

        assert_eq!(lock, state.path().join("reports/watch-lead-prs.lock"));
    }

    #[test]
    fn the_mailboxes_are_under_reports_in_the_state_dir_an_older_flat_file_read_first() {
        let state = tempfile::tempdir().unwrap();
        let reports = state.path().join("reports");
        fs::create_dir(&reports).unwrap();
        let flat = serde_json::to_string(&note("2026-12-05T10:00:00Z", "flat")).unwrap();
        fs::write(reports.join("lh-1.jsonl"), flat + "\n").unwrap();
        let authority = EmbeddedAuthority::at(state.path());

        let mailboxes = authority.mailboxes();
        mailboxes
            .append("lh-1", &note("2026-12-05T11:00:00Z", "new"))
            .unwrap();

        assert!(reports.join("lh-1/mailbox.jsonl").is_file());
        let (entries, _) = mailboxes.history("lh-1").unwrap();
        let texts: Vec<_> = entries
            .iter()
            .map(|e| match &e.body {
                Body::Note { text } => text.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(texts, ["flat", "new"]);
    }

    #[test]
    fn a_member_s_marks_are_files_named_member_dot_kind_beside_its_mailbox() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let marks = authority.mailboxes().marks();

        assert!(marks.create_new("lh-1", "blocked").unwrap());
        assert!(!marks.create_new("lh-1", "blocked").unwrap());
        marks.write("lead", "merges", "{}").unwrap();
        let added = ["a".to_string(), "b".to_string(), "a".to_string()];
        assert_eq!(marks.add_lines("lh-1", "notified", &added).unwrap(), 2);
        assert_eq!(marks.add_lines("lh-1", "notified", &added).unwrap(), 0);
        assert!(marks.create_new("", "notify-herdr.failed").unwrap());

        let reports = state.path().join("reports");
        assert!(reports.join("lh-1.blocked").is_file());
        assert!(reports.join(".notify-herdr.failed").is_file());
        assert_eq!(
            fs::read_to_string(reports.join("lead.merges")).unwrap(),
            "{}"
        );
        assert_eq!(
            fs::read_to_string(reports.join("lh-1.notified")).unwrap(),
            "a\nb\n"
        );
    }

    #[test]
    fn mem_authority_marks_can_be_made_read_listed_and_removed() {
        let authority = MemAuthority::<crate::ledger::MemLedger>::default();
        let marks = authority.mailboxes().marks();

        assert_eq!(marks.read("lead", "merges").unwrap(), None);
        marks.write("lead", "merges", "{\"since\":1}").unwrap();
        marks.create_new("lh-1", "blocked").unwrap();
        let stamp = marks.stamp("lh-1", "blocked").unwrap();

        assert_eq!(
            marks.read("lead", "merges").unwrap().as_deref(),
            Some("{\"since\":1}")
        );
        let listed = marks.list("blocked").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].0.as_str(), Some(listed[0].1)), ("lh-1", stamp));
        marks.remove("lh-1", "blocked").unwrap();
        marks.remove("lh-1", "blocked").unwrap();
        assert!(!marks.exists("lh-1", "blocked"));
        assert_eq!(marks.stamp("lh-1", "blocked").unwrap(), None);
    }

    #[test]
    fn a_held_mark_is_written_read_touched_and_removed_under_its_lock() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let marks = authority.mailboxes().marks();
        let reports = state.path().join("reports");

        let held = marks.hold("", "awaiting-w1:p1", Duration::from_secs(2));
        let held = held.unwrap();
        held.write("a-much-longer-lead").unwrap();
        held.write("lead-h").unwrap();
        assert_eq!(held.read().unwrap().as_deref(), Some("lead-h"));
        held.touch().unwrap();
        assert_eq!(held.read().unwrap().as_deref(), Some("lead-h"));
        assert!(reports.join(".awaiting-w1%3Ap1.lock").is_file());
        assert!(!reports.join(".awaiting-w1%3Ap1.new").exists());

        let again = marks.hold("", "awaiting-w1:p1", Duration::from_millis(50));
        let err = format!("{:#}", again.err().unwrap());
        assert!(err.contains("stayed locked"), "{err}");

        held.remove().unwrap();
        held.remove().unwrap();
        assert_eq!(held.read().unwrap(), None);
        drop(held);
        let touched = marks.hold("", "pane-label-w1:p1", Duration::from_secs(2));
        touched.unwrap().touch().unwrap();
        assert!(reports.join(".pane-label-w1%3Ap1").is_file());
    }

    #[test]
    #[cfg(unix)]
    fn a_held_mark_refuses_a_link_planted_at_the_mark_or_its_lock() {
        for planted in [
            ".pane-label-p0",
            ".pane-label-p0.lock",
            ".pane-label-p0.new",
        ] {
            let state = tempfile::tempdir().unwrap();
            let authority = EmbeddedAuthority::at(state.path());
            let reports = state.path().join("reports");
            fs::create_dir_all(&reports).unwrap();
            let target = state.path().join("settings.json");
            fs::write(&target, "the human's settings").unwrap();
            std::os::unix::fs::symlink(&target, reports.join(planted)).unwrap();
            let marks = authority.mailboxes().marks();

            let touched = (marks.hold("", "pane-label-p0", Duration::from_secs(2)))
                .and_then(|held| held.touch().and_then(|()| held.write("x")));

            assert!(touched.is_err(), "{planted}");
            assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
        }
    }

    #[test]
    fn store_marks_list_by_prefix_skipping_their_working_files() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let marks = authority.mailboxes().marks();
        let held = marks.hold("", "awaiting-w1:p1", Duration::from_secs(2));
        held.unwrap().write("lead-h").unwrap();
        marks.write("", "awaiting-w1:p2", "lead-h").unwrap();
        marks.write("lh-1", "awaiting-w1:p3", "lead-h").unwrap();
        marks.write("", "pane-label-w1:p4", "lead-h").unwrap();

        let named = marks.named("awaiting-").unwrap();

        assert_eq!(named, ["w1:p1", "w1:p2"]);
    }

    #[test]
    fn appended_text_lands_at_a_mark_s_end() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let marks = authority.mailboxes().marks();

        marks.append("watch-lead", "fired", "lead t0\n").unwrap();
        marks.append("watch-lead", "fired", "a key\n").unwrap();

        let fired = state.path().join("reports/watch-lead.fired");
        assert_eq!(fs::read_to_string(fired).unwrap(), "lead t0\na key\n");
    }

    /// Modules whose marks go through `Mailboxes::marks`, and text that would
    /// reach those files another way.
    const MARK_MODULES: &[&str] = &[
        "notify.rs",
        "pane_event.rs",
        "merge_alert.rs",
        "awaiting.rs",
        "pane_label.rs",
    ];
    const MARK_PATHS: &[&str] = &[
        "reports_dir()",
        ".join(format!(",
        "OpenOptions",
        "remove_file",
    ];

    #[test]
    fn modules_with_marks_reach_them_only_through_the_store() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for file in MARK_MODULES {
            let text = fs::read_to_string(src.join(file)).unwrap();
            for line in text.lines() {
                if line.trim_start().ends_with("mod tests {") {
                    break;
                }
                if !line.trim_start().starts_with("//")
                    && MARK_PATHS.iter().any(|text| line.contains(text))
                {
                    strays.push(format!("{file}: {}", line.trim()));
                }
            }
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    /// Mark file names, as `<member>.<kind>` or the store-wide
    /// `.notify-<sender>.failed`, which only the store builds from a kind.
    const MARK_FILES: &[&str] = &[
        ".notified",
        ".blocked",
        ".no-broker",
        ".block-recorded",
        ".block-reason",
        ".merges",
        ".notify-",
    ];

    #[test]
    fn only_the_mark_store_names_mark_files() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for path in rust_files(&src) {
            let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
            strays.extend(mark_file_strays(file, &fs::read_to_string(&path).unwrap()));
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    /// The one module that builds a mark's file name from its kind.
    const MARK_STORE: &str = "report.rs";

    fn mark_file_strays(file: &str, text: &str) -> Vec<String> {
        if file == MARK_STORE {
            return vec![];
        }
        let statements = statements(text);
        let bound: Vec<_> = statements.iter().filter_map(kind_binding).collect();
        statements
            .iter()
            .filter(|s| {
                let dotted = s.literals.iter().any(|l| l == "." || l.contains(".{"))
                    || DOT_BUILDERS.iter().any(|b| s.code.contains(b));
                let reaches_kind = s.literals.iter().any(|l| is_mark_kind(l))
                    || bound.iter().any(|(within, name)| {
                        within.is_none_or(|f| s.within.as_deref() == Some(f))
                            && holds_word(&s.code, name)
                    });
                s.literals
                    .iter()
                    .any(|l| MARK_FILES.iter().any(|name| l.contains(name)))
                    || (dotted && reaches_kind)
            })
            .map(|s| format!("{file}: {}", s.shown))
            .collect()
    }

    /// Code that puts a dot in a name without a `"."` or `".{"` literal.
    const DOT_BUILDERS: &[&str] = &[
        "'.'",
        "'\\x2e'",
        "'\\u{2e}'",
        "with_extension(",
        "set_extension(",
    ];

    /// A production statement, whole however rustfmt wraps it, and the fn
    /// it sits in.
    #[derive(Default)]
    struct Statement {
        code: String,
        literals: Vec<String>,
        shown: String,
        within: Option<String>,
    }

    /// `text`'s production statements, each without comments. One ends at a
    /// line whose code closes in `;`, or in `{`, `,` or `}` once its brackets
    /// close, so fields and match arms stay apart; before a line that starts
    /// with a binding; and for an attribute, at its closing `]`.
    fn statements(text: &str) -> Vec<Statement> {
        let mut comments = Comments::default();
        let mut within = None;
        let mut done = vec![];
        let mut open: Option<(Statement, isize)> = None;
        for line in production_lines(text) {
            let depth_before = comments.depth;
            let in_string = comments.string.is_some();
            let (code, defined) = comments.strip_naming(line);
            if defined.is_some() {
                within = defined;
            }
            if open.is_none() && code.trim().is_empty() {
                continue;
            }
            if !in_string && binding(&code).is_some() {
                done.extend(open.take().map(|(statement, _)| statement));
            }
            let (statement, opened_at) = open.get_or_insert_with(|| {
                let statement = Statement {
                    within: within.clone(),
                    ..Statement::default()
                };
                (statement, depth_before)
            });
            statement.code.push_str(&code);
            statement.code.push(' ');
            statement.literals.extend(
                comments
                    .literals
                    .split('\n')
                    .map(|l| l.replace("\\x2e", ".").replace("\\u{2e}", ".")),
            );
            if !statement.shown.is_empty() {
                statement.shown.push(' ');
            }
            statement.shown.push_str(line.trim());
            let end = code.trim_end();
            let closed = comments.depth <= *opened_at;
            let attribute = statement.code.trim_start().starts_with('#') && end.ends_with(']');
            let ends =
                end.ends_with(';') || (closed && (attribute || end.ends_with(['{', ',', '}'])));
            if comments.string.is_none() && ends {
                done.extend(open.take().map(|(statement, _)| statement));
            }
        }
        done.extend(open.map(|(statement, _)| statement));
        done
    }

    /// Whether `literal` is a mark's kind, or starts one's sibling such as
    /// `merges.lock`, as named in `MARK_FILES`.
    fn is_mark_kind(literal: &str) -> bool {
        MARK_FILES.iter().any(|name| {
            let kind = &name[1..];
            match kind.strip_suffix('-') {
                Some(_) => literal.starts_with(kind),
                None => {
                    literal == kind
                        || literal
                            .strip_prefix(kind)
                            .is_some_and(|rest| rest.starts_with('.'))
                }
            }
        })
    }

    /// The name `statement` binds to a mark kind with `let`, `const` or
    /// `static`, and for a `let` the fn it binds it in.
    fn kind_binding(statement: &Statement) -> Option<(Option<&str>, String)> {
        if !statement.literals.iter().any(|l| is_mark_kind(l)) {
            return None;
        }
        let (keyword, rest) = binding(&statement.code)?;
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let within = keyword
            .starts_with("let")
            .then_some(statement.within.as_deref())
            .flatten();
        (!name.is_empty()).then_some((within, name))
    }

    /// The keyword of the binding `code` starts with, past any attributes
    /// and visibility, and the code after it.
    fn binding(code: &str) -> Option<(&'static str, &str)> {
        let code = after_attributes(code);
        let code = code
            .strip_prefix("pub ")
            .or_else(|| Some(code.strip_prefix("pub(")?.split_once(") ")?.1))
            .unwrap_or(code);
        ["let mut ", "let ", "const ", "static "]
            .into_iter()
            .find_map(|keyword| Some((keyword, code.strip_prefix(keyword)?)))
    }

    /// `code` past any `#[...]` attributes it starts with.
    fn after_attributes(code: &str) -> &str {
        let mut rest = code.trim_start();
        while rest.starts_with("#[") {
            let closes = |end: &usize| {
                let mut read = Comments::default();
                read.strip(&rest[..=*end]);
                read.depth == 0 && read.string.is_none()
            };
            let Some(end) = rest.match_indices(']').map(|(at, _)| at).find(closes) else {
                break;
            };
            rest = rest[end + 1..].trim_start();
        }
        rest
    }

    fn holds_word(code: &str, word: &str) -> bool {
        let is_ident = |c: char| c.is_alphanumeric() || c == '_';
        code.match_indices(word).any(|(at, _)| {
            !code[..at].ends_with(is_ident) && !code[at + word.len()..].starts_with(is_ident)
        })
    }

    #[test]
    fn the_mark_file_check_catches_a_planted_write_but_not_a_kind() {
        let text = "fn retire(dir: &Path, name: &str, spawned: &Spawned) {\n\
                std::fs::write(dir.join(format!(\"{name}.blocked\")), \"\");\n\
                let lock = dir.join(\"lead.merges.lock\");\n\
                let failed = dir.join(\".notify-herdr.failed\");\n\
                marks.create_new(name, \"blocked\");\n\
                marks.remove(name, \"merges.lock\");\n\
                let kind = \"notify-herdr.failed\";\n\
                if spawned.blocked {}\n\
                // a comment naming lead.merges\n\
            }\n";

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: std::fs::write(dir.join(format!(\"{name}.blocked\")), \"\");",
                "retire.rs: let lock = dir.join(\"lead.merges.lock\");",
                "retire.rs: let failed = dir.join(\".notify-herdr.failed\");",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_holds_the_ledger_to_it_too() {
        let text = "fn mark(dir: &Path, name: &str) {\n\
                std::fs::write(dir.join(format!(\"{name}.blocked\")), \"\");\n\
            }\n";

        assert_eq!(
            mark_file_strays("ledger.rs", text),
            ["ledger.rs: std::fs::write(dir.join(format!(\"{name}.blocked\")), \"\");"]
        );
        assert_eq!(mark_file_strays("report.rs", text), Vec::<String>::new());
    }

    #[test]
    fn the_mark_file_check_catches_a_built_mark_name() {
        let text = "fn retire(dir: &Path, name: &str, x: &str) {\n\
                let a = dir.join(format!(\"{name}.{}\", \"blocked\"));\n\
                let b = dir.join(name.to_owned() + \".\" + \"notified\");\n\
                let c = dir.join(concat!(\"lead\", \".\", \"merges\"));\n\
                let kind = \"no-broker\";\n\
                let d = dir.join(format!(\"{name}.{kind}\"));\n\
                let e = dir.join(\".\".to_owned() + \"notify-\" + x + \".failed\");\n\
                let status = \"blocked\";\n\
                let f = dir.join(format!(\"{name}.{}.tmp\", std::process::id()));\n\
                let g = Path::new(\".\");\n\
            }\n";

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: let a = dir.join(format!(\"{name}.{}\", \"blocked\"));",
                "retire.rs: let b = dir.join(name.to_owned() + \".\" + \"notified\");",
                "retire.rs: let c = dir.join(concat!(\"lead\", \".\", \"merges\"));",
                "retire.rs: let d = dir.join(format!(\"{name}.{kind}\"));",
                "retire.rs: let e = dir.join(\".\".to_owned() + \"notify-\" + x + \".failed\");",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_binds_a_kind_const_of_any_visibility() {
        let text = "pub(crate) const KIND: &str = \"blocked\";\n\
            pub(super) const OTHER: &str = \"merges\";\n\
            pub(in crate::herd) static THIRD: &str = \"notified\";\n\
            fn retire(dir: &Path, name: &str) {\n\
                let a = dir.join(format!(\"{name}.{KIND}\"));\n\
                let b = dir.join(format!(\"{name}.{OTHER}\"));\n\
                let c = dir.join(format!(\"{name}.{THIRD}\"));\n\
            }\n";

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: let a = dir.join(format!(\"{name}.{KIND}\"));",
                "retire.rs: let b = dir.join(format!(\"{name}.{OTHER}\"));",
                "retire.rs: let c = dir.join(format!(\"{name}.{THIRD}\"));",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_reads_a_wrapped_statement_whole() {
        let text = "const KIND: &str =\n    \"no-broker\";\n\
            fn retire(dir: &Path, name: &str) {\n    \
                let a = dir.join(format!(\n        \"{name}.{}\",\n        \"blocked\"\n    ));\n    \
                let b = dir\n        .join(name)\n        .with_extension(\"merges\");\n    \
                let c = dir.join(format!(\"{name}{}{}\", '.', \"notified\"));\n    \
                let d = dir.join(format!(\"{name}\\x2e{}\", \"blocked\"));\n    \
                let e = dir.join(format!(\n        \"{name}.{KIND}\"\n    ));\n    \
                let f = dir.join(name).with_extension(\"tmp\");\n    \
                let g = [\n        \".\",\n    ];\n    \
                let h = \"blocked\";\n\
            }\n";

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: let a = dir.join(format!( \"{name}.{}\", \"blocked\" ));",
                "retire.rs: let b = dir .join(name) .with_extension(\"merges\");",
                "retire.rs: let c = dir.join(format!(\"{name}{}{}\", '.', \"notified\"));",
                "retire.rs: let d = dir.join(format!(\"{name}\\x2e{}\", \"blocked\"));",
                "retire.rs: let e = dir.join(format!( \"{name}.{KIND}\" ));",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_binds_a_kind_under_an_attribute_or_after_an_open_comment() {
        let text = "#[allow(dead_code)]\n\
            const KIND: &str = \"blocked\";\n\
            fn retire(dir: &Path, name: &str) {\n\
                #[cfg(unix)]\n\
                let unix = \"merges\";\n\
                tidy(); /* a note\n\
                that runs on */\n\
                let noted = \"notified\";\n\
                let a = dir.join(format!(\"{name}.{KIND}\"));\n\
                let b = dir.join(format!(\"{name}.{unix}\"));\n\
                let c = dir.join(format!(\"{name}.{noted}\"));\n\
            }\n";

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: let a = dir.join(format!(\"{name}.{KIND}\"));",
                "retire.rs: let b = dir.join(format!(\"{name}.{unix}\"));",
                "retire.rs: let c = dir.join(format!(\"{name}.{noted}\"));",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_reads_a_block_argument_with_its_call() {
        let text = r#"fn retire(dir: &Path, name: &str, k: u8) {
    let a = dir.join(format!(
        "{name}.{}",
        match k {
            0 => "blocked",
            _ => "other",
        }
    ));
    let b = dir.join(format!(
        "{name}.{}",
        if k == 0 {
            "other"
        } else {
            "merges"
        }
    ));
    let status = "blocked";
}
"#;

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: let a = dir.join(format!( \"{name}.{}\", match k { 0 => \"blocked\", _ => \"other\", } ));",
                "retire.rs: let b = dir.join(format!( \"{name}.{}\", if k == 0 { \"other\" } else { \"merges\" } ));",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_reads_a_binding_s_word_in_a_string_as_text() {
        for keyword in ["let", "const", "static"] {
            for (open, close) in [("\"", "\""), ("r#\"", "\"#")] {
                let text = format!(
                    r##"fn retire(dir: &Path, name: &str) {{
    let a = dir.join(format!(
        "{{name}}.{{}}{{}}",
        {open}a note
{keyword} it be{close},
        "blocked"
    ));
}}
"##
                );

                assert_eq!(
                    mark_file_strays("retire.rs", &text),
                    [format!(
                        "retire.rs: let a = dir.join(format!( \"{{name}}.{{}}{{}}\", {open}a note {keyword} it be{close}, \"blocked\" ));"
                    )],
                    "{keyword} in {open}"
                );
            }
        }
    }

    #[test]
    fn the_mark_file_check_binds_a_kind_that_opens_a_closure_s_body() {
        let text = r#"fn retire(dir: &Path, names: &[&str]) {
    names.iter().for_each(|name| {
        let kind = "blocked";
        remove(dir.join(format!("{name}.{kind}")));
    });
}
"#;

        assert_eq!(
            mark_file_strays("retire.rs", text),
            ["retire.rs: remove(dir.join(format!(\"{name}.{kind}\")));"]
        );
    }

    #[test]
    fn the_mark_file_check_binds_an_attributed_kind_atop_a_closure_s_body() {
        for attributed in [
            "#[allow(unused)]\n        let kind",
            "#[allow(unused)] let kind",
        ] {
            let text = format!(
                r#"fn retire(dir: &Path, names: &[&str]) {{
    names.iter().for_each(|name| {{
        {attributed} = "blocked";
        remove(dir.join(format!("{{name}}.{{kind}}")));
    }});
}}
"#
            );

            assert_eq!(
                mark_file_strays("retire.rs", &text),
                ["retire.rs: remove(dir.join(format!(\"{name}.{kind}\")));"],
                "{attributed}"
            );
        }
    }

    #[test]
    fn the_mark_file_check_binds_a_visible_kind_atop_a_closure_s_body() {
        for binding in [
            "pub const KIND",
            "pub(crate) const KIND",
            "pub(in crate::herd) static KIND",
            "#[allow(unused)] pub(super) const KIND",
        ] {
            let text = format!(
                r#"fn retire(dir: &Path, names: &[&str]) {{
    names.iter().for_each(|name| {{
        {binding}: &str = "blocked";
        remove(dir.join(format!("{{name}}.{{KIND}}")));
    }});
}}
"#
            );

            assert_eq!(
                mark_file_strays("retire.rs", &text),
                ["retire.rs: remove(dir.join(format!(\"{name}.{KIND}\")));"],
                "{binding}"
            );
        }
    }

    #[test]
    fn the_mark_file_check_binds_a_kind_after_a_block_atop_a_closure_s_body() {
        let text = r#"fn retire(dir: &Path, names: &[&str]) {
    names.iter().for_each(|name| {
        match name.len() {
            _ => {}
        }
        let kind = "blocked";
        remove(dir.join(format!("{name}.{kind}")));
    });
}
"#;

        assert_eq!(
            mark_file_strays("retire.rs", text),
            ["retire.rs: remove(dir.join(format!(\"{name}.{kind}\")));"]
        );
    }

    #[test]
    fn the_mark_file_check_binds_a_kind_on_its_attribute_s_line() {
        let text = r#"#[doc = "a ] in text"] #[allow(dead_code)] pub(crate) const KIND: &str = "blocked";
fn retire(dir: &Path, name: &str) {
    #[cfg(any(unix, windows))] let g = "merges";
    let a = dir.join(format!("{name}.{KIND}"));
    let b = dir.join(format!("{name}.{g}"));
}
"#;

        assert_eq!(
            mark_file_strays("retire.rs", text),
            [
                "retire.rs: let a = dir.join(format!(\"{name}.{KIND}\"));",
                "retire.rs: let b = dir.join(format!(\"{name}.{g}\"));",
            ]
        );
    }

    #[test]
    fn the_mark_file_check_scopes_a_let_binding_to_its_fn() {
        let text = "fn alert(dir: &Path, name: &str) {\n\
                let msg = \"merges\";\n\
                let a = dir.join(format!(\"{name}.{msg}\"));\n\
            }\n\
            fn describe(name: &str, msg: &str) -> String {\n\
                format!(\"{name}.{msg}\")\n\
            }\n";

        assert_eq!(
            mark_file_strays("retire.rs", text),
            ["retire.rs: let a = dir.join(format!(\"{name}.{msg}\"));"]
        );
    }

    /// Text naming a mailbox's, its cursors' or its marks' files, or
    /// building the store from a path, which only the embedded modules may hold.
    const MAILBOX_FILES: &[&str] = &[
        "mailbox.jsonl",
        "\".cursor",
        ".watch-cursor",
        ".done-cursor",
        ".awaiting-",
        ".pane-label-",
        ".fired\"",
        "Mailboxes::at(",
        "Mailboxes::in_state(",
    ];

    /// Text building a `<name>.jsonl` file name, as the flat mailbox's is.
    const JSONL_BUILDERS: &[&str] = &["with_extension(\"jsonl\")", "set_extension(\"jsonl\")"];

    /// Whether `line` holds a string ending `.jsonl` that isn't a fixed
    /// `"<word>.jsonl"`, as `format!`, `+` and `concat()` build a name from one.
    fn builds_jsonl_name(line: &str) -> bool {
        line.match_indices(".jsonl\"").any(|(at, _)| {
            !line[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-')
        })
    }

    /// The embedded modules: the store itself, and the file ledger, which
    /// marks a member's start in its mailbox; and a joined machine's copy of
    /// the mailboxes its authority serves.
    const MAILBOX_MODULES: &[&str] = &["authority.rs", "report.rs", "ledger.rs", "joined.rs"];

    /// Modules that build `<name>.jsonl` files that aren't mailboxes: Claude
    /// transcripts, gate run logs, and a joined machine's outbox.
    const JSONL_MODULES: &[&str] = &[
        "continuation.rs",
        "gate_runs.rs",
        "serve/journal.rs",
        "host_loop/outbox.rs",
        "transcript_bench.rs",
    ];

    #[test]
    fn only_the_embedded_modules_name_mailbox_files() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for path in rust_files(&src) {
            let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
            if !MAILBOX_MODULES.contains(&file) {
                strays.extend(mailbox_file_strays(
                    file,
                    &fs::read_to_string(&path).unwrap(),
                ));
            }
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    fn mailbox_file_strays(file: &str, text: &str) -> Vec<String> {
        let jsonl_allowed = JSONL_MODULES.contains(&file);
        production_lines(text)
            .filter(|line| !line.trim_start().starts_with("//"))
            .filter(|line| {
                MAILBOX_FILES.iter().any(|name| line.contains(name))
                    || (!jsonl_allowed
                        && (builds_jsonl_name(line)
                            || JSONL_BUILDERS.iter().any(|b| line.contains(b))))
            })
            .map(|line| format!("{file}: {}", line.trim()))
            .collect()
    }

    #[test]
    fn the_mailbox_file_check_catches_a_new_flat_mailbox_read() {
        let text = "fn run_other(dir: &Path, name: &str) {\n    let flat = fs::read(dir.join(format!(\"{name}.jsonl\")));\n    let old = dir.join(name).with_extension(\"jsonl\");\n}\n";

        assert_eq!(
            mailbox_file_strays("main.rs", text),
            [
                "main.rs: let flat = fs::read(dir.join(format!(\"{name}.jsonl\")));",
                "main.rs: let old = dir.join(name).with_extension(\"jsonl\");",
            ]
        );
        assert_eq!(
            mailbox_file_strays("continuation.rs", text),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_mailbox_file_check_catches_a_jsonl_name_built_by_concatenation() {
        let text = "fn run_other(dir: &Path, name: &str) {\n    let a = dir.join(name.to_string() + \".jsonl\");\n    let b = dir.join([name, \".jsonl\"].concat());\n    let fixed = dir.join(\"s1.jsonl\");\n}\n";

        assert_eq!(
            mailbox_file_strays("main.rs", text),
            [
                "main.rs: let a = dir.join(name.to_string() + \".jsonl\");",
                "main.rs: let b = dir.join([name, \".jsonl\"].concat());",
            ]
        );
    }

    #[test]
    fn the_mailbox_file_check_scans_production_code_after_a_test_module() {
        let text = "#[cfg(test)]\nmod shepherd_tests {\n    fn a() {\n        let p = dir.join(\"mailbox.jsonl\");\n    }\n}\n\nfn after(dir: &Path) {\n    let p = dir.join(\"mailbox.jsonl\");\n}\n";

        assert_eq!(
            mailbox_file_strays("main.rs", text),
            ["main.rs: let p = dir.join(\"mailbox.jsonl\");"]
        );
    }

    /// `text`'s lines outside its `#[cfg(test)]` and `#[cfg(all(test, unix))]` items, each with its
    /// attributes and comments. An item ends on its first line if that ends
    /// in `;`, `}` or `,` (a field, variant or arm), or else at the first line
    /// at its indent that opens with a closing bracket and ends in one of
    /// those, as rustfmt writes it. Brackets aren't counted, as strings hold them.
    fn production_lines(text: &str) -> impl Iterator<Item = &str> {
        enum Skip {
            No,
            Attributes,
            To(String),
        }
        let mut skip = Skip::No;
        let mut comments = Comments::default();
        text.lines().filter(move |line| {
            let code = comments.strip(line);
            let ends_item = code.trim_end().ends_with(['}', ';', ',']);
            match &skip {
                Skip::No
                    if matches!(
                        line.trim(),
                        "#[cfg(test)]" | "#[cfg(all(test, unix))]" | "#[cfg(all(test, windows))]"
                    ) =>
                {
                    skip = Skip::Attributes
                }
                Skip::No => return true,
                Skip::Attributes
                    if code.trim().is_empty() || code.trim_start().starts_with("#[") => {}
                Skip::Attributes if ends_item => skip = Skip::No,
                Skip::Attributes => {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    skip = Skip::To(indent.to_string());
                }
                Skip::To(indent) => {
                    let closes = line
                        .strip_prefix(indent.as_str())
                        .is_some_and(|rest| rest.starts_with(['}', ']', ')']));
                    if closes && ends_item {
                        skip = Skip::No;
                    }
                }
            }
            false
        })
    }

    #[test]
    fn production_lines_skip_each_cfg_test_item() {
        let text = "fn a() {}\n#[cfg(test)]\nuse x::Y; // fakes\n#[cfg(test)]\n#[derive(Default)]\nstruct S {\n    f: u8,\n}\nfn b() {}\n#[cfg(test)]\nfn route(\n    x: u8,\n) {\n    x;\n}\n#[cfg(test)]\nmod key_tests {\n    mod inner {\n    }\n}\nfn c() {}\n#[cfg(test)]\nfn fake() {}\n#[cfg(test)]\nconst ALL: [&str; 1] = [\n    \"a\",\n];\n#[cfg(test)]\nuse x::{\n    A,\n};\n#[cfg(test)]\nstruct H(\n    u8,\n);\nfn d() {}\n#[cfg(test)]\n\nfn spaced() {\n}\nfn e() {}\n#[cfg(test)]\n/* a stand-in */\nfn commented() {\n}\nfn f() {}\n#[cfg(test)]\nconst URL: &str = \"http://x\";\nfn g() {}\n#[cfg(test)]\n/* a stand-in */ fn inline() {}\nfn h() {}\nfn i() {\n    #[cfg(test)]\n    *X.lock() = 1;\n    y();\n}\n#[cfg(all(test, unix))]\nmod unix_tests {\n    fn t() {}\n}\nfn j() {}\n#[cfg(all(test, windows))]\nmod windows_tests {\n    fn t() {}\n}\nfn k() {}\n";

        assert_eq!(
            production_lines(text).collect::<Vec<_>>(),
            [
                "fn a() {}",
                "fn b() {}",
                "fn c() {}",
                "fn d() {}",
                "fn e() {}",
                "fn f() {}",
                "fn g() {}",
                "fn h() {}",
                "fn i() {",
                "    y();",
                "}",
                "fn j() {}",
                "fn k() {}",
            ]
        );
    }

    #[test]
    fn production_lines_keep_code_after_a_cfg_test_field_variant_arm_or_documented_item() {
        let text = "struct Ctx {
    dir: PathBuf,
    #[cfg(test)]
    fake: bool,
}
fn a() {}
enum E {
    #[cfg(test)]
    /// A stand-in.
    Fake,
}
fn b(x: u8) -> u8 {
    match x {
        #[cfg(test)]
        0 => {
            1
        },
        #[cfg(test)]
        1 => 2,
        _ => 3,
    }
}
#[cfg(test)]
/// A fake.
fn fake() {}
fn c() {}
";

        assert_eq!(
            production_lines(text).collect::<Vec<_>>(),
            [
                "struct Ctx {",
                "    dir: PathBuf,",
                "}",
                "fn a() {}",
                "enum E {",
                "}",
                "fn b(x: u8) -> u8 {",
                "    match x {",
                "        _ => 3,",
                "    }",
                "}",
                "fn c() {}",
            ]
        );
    }

    #[test]
    fn production_lines_keep_code_after_a_cfg_test_raw_string_or_multi_line_comment() {
        let drive =
            "#[cfg(test)]\nconst DRIVE: &str = r\"C:\\\"; // a drive\nfn a() {\n    x();\n}\n";
        let url = "#[cfg(test)]\nconst URL: &str = r#\"a \" // b\"#;\nfn b() {\n    x();\n}\n";
        let comment =
            "#[cfg(test)]\n/*\n * A stand-in.\n */\nfn fake() {}\nfn c() {\n    x();\n}\n";

        for (text, function) in [
            (drive, "fn a() {"),
            (url, "fn b() {"),
            (comment, "fn c() {"),
        ] {
            assert_eq!(
                production_lines(text).collect::<Vec<_>>(),
                [function, "    x();", "}"],
                "{text}"
            );
        }
    }

    /// Functions outside `report.rs` that may build a mailbox path through
    /// `report::local`, which takes any directory. Each takes its state dir
    /// from a `local_paths()` caller.
    const REPORT_LOCAL_CALLERS: &[(&str, &str)] = &[
        // The mailboxes' dir, from the state dir.
        ("doctor.rs", "state_checks"),
        ("main.rs", "run_herd"),
        ("main.rs", "run_view"),
        // A member's mailbox files under that dir: those doctor checks,
        // herd remove deletes, and the TUI's mail view names.
        ("doctor.rs", "mailbox_checks"),
        ("herd/remove.rs", "member_files"),
        ("herd/remove.rs", "mailbox_dirs"),
        ("tui/mail.rs", "read"),
        // The watch locks beside them.
        ("watch.rs", "in_state"),
        // A joined machine's copy of the mailboxes its authority serves.
        ("joined/copies.rs", "copy"),
    ];

    #[test]
    fn only_the_pinned_callers_build_mailbox_paths_through_report_local() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for path in rust_files(&src) {
            let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
            if file != "report.rs" && file != "authority.rs" {
                strays.extend(report_local_strays(
                    file,
                    &fs::read_to_string(&path).unwrap(),
                ));
            }
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    fn report_local_strays(file: &str, text: &str) -> Vec<String> {
        let mut strays = vec![];
        let (mut function, mut closing) = (String::new(), String::new());
        let mut comments = Comments::default();
        for line in production_lines(text) {
            let (code, defined) = comments.strip_naming(line);
            if let Some(name) = defined {
                let indent = &line[..line.len() - line.trim_start().len()];
                closing = if code.trim_end().ends_with(['}', ';']) {
                    code.trim_end().to_string()
                } else {
                    format!("{indent}}}")
                };
                function = name;
            }
            let allowed = REPORT_LOCAL_CALLERS
                .iter()
                .any(|&(f, func)| f == file && func == function);
            if (code.contains("local::") || code.contains("local as ")) && !allowed {
                strays.push(format!("{file}: {function}: {}", line.trim()));
            }
            if code.trim_end() == closing {
                (function, closing) = (String::new(), String::new());
            }
        }
        strays
    }

    #[test]
    fn the_report_local_check_catches_a_new_mailbox_path_from_any_dir() {
        let text = "use crate::report::{Mailboxes, local as paths};\nfn run_other(dir: &Path, name: &str) {\n    let path = report::local::mailbox(dir, name);\n    let flat = local::flat_mailbox(dir, name);\n}\n";

        assert_eq!(
            report_local_strays("main.rs", text),
            [
                "main.rs: : use crate::report::{Mailboxes, local as paths};",
                "main.rs: run_other: let path = report::local::mailbox(dir, name);",
                "main.rs: run_other: let flat = local::flat_mailbox(dir, name);",
            ]
        );
    }

    #[test]
    fn the_report_local_check_credits_no_item_after_a_pinned_function_to_it() {
        let text = "fn run_view(dir: &Path) {\n    let mailboxes = report::local::dir(dir);\n}\nstatic PROBE: fn(&Path) -> PathBuf = report::local::dir;\nfn run_herd() {}\nconst DIR: fn(&Path) -> PathBuf = report::local::dir;\n";

        assert_eq!(
            report_local_strays("main.rs", text),
            [
                "main.rs: : static PROBE: fn(&Path) -> PathBuf = report::local::dir;",
                "main.rs: : const DIR: fn(&Path) -> PathBuf = report::local::dir;",
            ]
        );
    }

    #[test]
    fn the_report_local_check_ends_a_pinned_function_at_a_commented_closing_brace() {
        let text = "fn run_view(dir: &Path) {\n    let mailboxes = report::local::dir(dir);\n} // run_view\nstatic PROBE: fn(&Path) -> PathBuf = report::local::dir;\nfn run_herd() {} // inline\nconst DIR: fn(&Path) -> PathBuf = report::local::dir;\n";

        assert_eq!(
            report_local_strays("main.rs", text),
            [
                "main.rs: : static PROBE: fn(&Path) -> PathBuf = report::local::dir;",
                "main.rs: : const DIR: fn(&Path) -> PathBuf = report::local::dir;",
            ]
        );
    }

    #[test]
    fn the_report_local_check_skips_comments_but_not_strings() {
        let text = "fn run_other(dir: &Path) {\n    /*\nfn run_view() {\n    */\n    let path = report::local::mailbox(dir, name);\n    let u = \"https://x\"; let flat = report::local::dir(dir);\n    let x = 1; // as report::local::dir does\n}\n";

        assert_eq!(
            report_local_strays("main.rs", text),
            [
                "main.rs: run_other: let path = report::local::mailbox(dir, name);",
                "main.rs: run_other: let u = \"https://x\"; let flat = report::local::dir(dir);",
            ]
        );
    }

    #[test]
    fn a_pause_is_a_file_named_for_its_herd_in_the_state_dir_s_paused_dir() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let paused = authority.paused();

        paused
            .write("prs", "2026-12-05T10:00:00Z", Some("freeze"))
            .unwrap();

        let file = state.path().join("paused/prs");
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"since": "2026-12-05T10:00:00Z", "reason": "freeze"})
        );
        let pause = paused.read("prs").pause().unwrap();
        assert_eq!(pause.since.as_deref(), Some("2026-12-05T10:00:00Z"));
        assert_eq!(paused.all().unwrap().len(), 1);
        assert!(paused.remove("prs").unwrap());
        assert!(!file.exists());
        assert!(!paused.remove("prs").unwrap());
    }

    #[test]
    fn a_pause_store_refuses_a_name_no_herd_can_have() {
        let state = tempfile::tempdir().unwrap();
        let ledger = state.path().join("ledger.json");
        fs::write(&ledger, "{}").unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let mem = MemPaused::default();
        let stores: [&dyn Paused; 2] = [authority.paused(), &mem];

        for paused in stores {
            for name in ["../ledger.json", ".hidden", ""] {
                let wrote = paused.write(name, "2026-12-05T10:00:00Z", None);
                assert!(wrote.is_err(), "write {name:?}");
                assert!(paused.remove(name).is_err(), "remove {name:?}");
            }
        }
        assert!(ledger.exists());
    }

    #[test]
    fn a_store_deletes_only_what_sits_under_its_own_dir() {
        let state = tempfile::tempdir().unwrap();
        let outside = state.path().join("ledger.json");
        fs::write(&outside, "{}").unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let escaping = state.path().join("handoffs/lh-1/../../ledger.json");
        fs::create_dir_all(state.path().join("handoffs/lh-1")).unwrap();
        fs::create_dir_all(state.path().join("paused")).unwrap();

        for stored in [&outside, &escaping] {
            let stored = Stored::at(stored).unwrap().unwrap();
            assert!(authority.handoffs().delete(&stored).is_err(), "{stored}");
            assert!(authority.paused().delete(&stored).is_err(), "{stored}");
        }
        assert!(outside.exists());
    }

    #[test]
    fn a_handoff_s_written_time_is_its_file_s_modified_time() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let handoffs = authority.handoffs();
        let written = state.path().join("handoffs/lh-1/handoff.md");
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        fs::write(&written, "## State\n").unwrap();
        let at = humantime::parse_rfc3339("2026-12-05T10:00:00Z").unwrap();
        fs::File::options()
            .write(true)
            .open(&written)
            .unwrap()
            .set_modified(at)
            .unwrap();

        let found = handoffs.find("lh-1").unwrap();
        assert_eq!(handoffs.written_at(&found).unwrap(), Some(at));
        fs::remove_file(&written).unwrap();
        assert_eq!(handoffs.written_at(&found).unwrap(), None);
    }

    #[test]
    fn a_handoff_is_read_from_its_agent_s_dir_and_set_aside_beside_it() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let handoffs = authority.handoffs();
        assert_eq!(handoffs.find("lh-1"), None);
        let written = state.path().join("handoffs/lh-1/handoff.md");
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        fs::write(&written, "## State\n").unwrap();

        assert_eq!(handoffs.find("lh-1"), Some(written.clone()));
        let aside = handoffs.set_aside("lh-1", &written).unwrap();

        let prev = state.path().join("handoffs/lh-1/prev.md");
        assert_eq!(aside.prev, prev);
        assert_eq!(fs::read_to_string(prev).unwrap(), "## State\n");
        assert_eq!(handoffs.find("lh-1"), None);
        assert!(
            handoffs
                .missing("lh-1")
                .contains(&written.display().to_string())
        );
    }

    #[test]
    fn herd_definitions_are_read_from_the_config_dir_s_herds_dir_not_the_state_dir() {
        let state = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let herds = config.path().join("herds");
        fs::create_dir(&herds).unwrap();
        fs::write(herds.join("prs.toml"), "repo = \"/src/prs\"\n").unwrap();
        fs::write(herds.join("docs.toml"), "repo = \"/src/docs\"\n").unwrap();
        fs::write(herds.join(".draft.toml"), "repo = ").unwrap();
        fs::write(herds.join("prs-lead.md"), "lead {herd}\n").unwrap();
        fs::create_dir(state.path().join("herds")).unwrap();
        fs::write(state.path().join("herds/stray.toml"), "").unwrap();
        let authority = EmbeddedAuthority::new(state.path(), Some(config.path()));
        let definitions = authority.herds();

        assert_eq!(definitions.names().unwrap(), ["docs", "prs"]);
        assert_eq!(definitions.read("prs").unwrap(), "repo = \"/src/prs\"\n");
        assert!(definitions.defines("prs").unwrap());
        assert!(!definitions.defines("stray").unwrap());
        assert_eq!(definitions.location("prs").unwrap(), herds.join("prs.toml"));
        let prompt = Path::new("prs-lead.md");
        assert_eq!(definitions.read_prompt(prompt).unwrap(), "lead {herd}\n");
        assert_eq!(
            definitions.prompt_location(prompt),
            herds.join("prs-lead.md")
        );
        let missing = definitions.read("stray").unwrap_err();
        assert!(
            format!("{missing:#}")
                .starts_with(&format!("read {}", herds.join("stray.toml").display())),
            "{missing:#}"
        );
        assert!(definitions.read("../prs").is_err());
        fs::create_dir(herds.join("dir.toml")).unwrap();
        assert!(definitions.present("dir").unwrap());
        assert!(!definitions.defines("dir").unwrap());
        assert!(!definitions.present("stray").unwrap());
    }

    #[test]
    fn a_herd_s_sweep_holds_its_definition_and_the_prompts_only_it_names() {
        let state = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let herds = config.path().join("herds");
        fs::create_dir(&herds).unwrap();
        fs::write(
            herds.join("old.toml"),
            "repo = \"/r\"\n[lead]\nprompt_file = \"old-lead.md\"\n\
             [template.t]\nprompt_file = \"shared.md\"\n",
        )
        .unwrap();
        fs::write(herds.join("old-lead.md"), "lead\n").unwrap();
        fs::write(herds.join("shared.md"), "shared\n").unwrap();
        fs::write(
            herds.join("twin.toml"),
            "repo = \"/r\"\n[lead]\nprompt_file = \"shared.md\"\n",
        )
        .unwrap();
        let authority = EmbeddedAuthority::new(state.path(), Some(config.path()));
        let definitions = authority.herds();

        let definition = definitions.stored("old").unwrap().unwrap();
        let prompts = definitions.own_prompts("old", Path::new("/home/me"));

        assert_eq!(
            definition.to_string(),
            herds.join("old.toml").display().to_string()
        );
        assert_eq!(
            prompts,
            [
                Ok(Stored(herds.join("old-lead.md"))),
                Err(format!(
                    "{}: {} names it",
                    herds.join("shared.md").display(),
                    herds.join("twin.toml").display()
                )),
            ]
        );
        definitions.delete(&definition).unwrap();
        definitions.delete(prompts[0].as_ref().unwrap()).unwrap();
        assert!(!herds.join("old.toml").exists());
        assert!(!herds.join("old-lead.md").exists());
        assert!(definitions.stored("old").unwrap().is_none());
        let outside = config.path().join("elsewhere.md");
        fs::write(&outside, "x\n").unwrap();
        let refused = definitions.delete(&Stored(outside.clone())).unwrap_err();
        assert!(
            format!("{refused:#}").starts_with("refused: "),
            "{refused:#}"
        );
        assert!(outside.exists());
    }

    #[test]
    fn with_no_config_dir_every_herd_read_says_so() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::new(state.path(), None);
        let definitions = authority.herds();

        assert!(definitions.names().unwrap_err().is::<NoConfigDir>());
        let err = definitions.read("prs").unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "no config dir (set HOME, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR)"
        );
    }

    #[test]
    fn a_test_s_pauses_round_trip_in_memory() {
        let authority = MemAuthority::<crate::ledger::MemLedger>::default();
        let paused = authority.paused();

        paused.write("prs", "2026-12-05T10:00:00Z", None).unwrap();

        assert!(paused.read("prs").pause().is_some());
        assert!(paused.read("docs").pause().is_none());
        assert!(paused.remove("prs").unwrap());
        assert!(paused.all().unwrap().is_empty());
    }

    #[test]
    fn the_brief_locks_are_flocks_on_feed_lock_and_locks_after_merge_lock() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let locks = authority.locks();
        assert!(!locks.feeding().unwrap());

        let _feed = locks.feed().unwrap();
        let _after_merge = locks.after_merge(Duration::ZERO).unwrap();

        assert!(locks.feeding().unwrap());
        for held in ["feed.lock", "locks/after-merge.lock"] {
            let file = fs::File::open(state.path().join(held)).unwrap();
            assert!(
                crate::lock::Lock::try_take(file).unwrap().is_none(),
                "{held}"
            );
        }
    }

    #[test]
    fn gate_runs_are_a_file_per_herd_in_the_state_dir_s_gates_dir() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());
        let gates = authority.gates();
        let run: GateRun = serde_json::from_value(serde_json::json!({
            "head": "a1",
            "base": "origin/main",
            "base_sha": "b2",
            "started": "2026-12-09T10:00:00Z",
            "ended": "2026-12-09T10:05:00Z",
            "outcome": "pass",
        }))
        .unwrap();

        gates.record("prs", &run).unwrap();

        let file = state.path().join("gates/prs.jsonl");
        assert!(file.exists());
        assert_eq!(gates.read("prs"), (vec![run], vec![]));
        let stored = gates.stored("prs").unwrap();
        let shown: Vec<String> = stored.iter().map(ToString::to_string).collect();
        let lock = state.path().join("gates/prs.lock");
        assert_eq!(
            shown,
            [file.display().to_string(), lock.display().to_string()]
        );
        for stored in &stored {
            gates.delete(stored).unwrap();
        }
        assert_eq!(gates.read("prs"), (vec![], vec![]));
    }

    #[test]
    fn a_sweep_of_in_memory_gates_drops_only_that_herd_s_runs() {
        let gates = MemGates::default();
        let run: GateRun = serde_json::from_value(serde_json::json!({
            "head": "a1",
            "base": "origin/main",
            "base_sha": "b2",
            "started": "2026-12-09T10:00:00Z",
            "ended": "2026-12-09T10:05:00Z",
            "outcome": "pass",
        }))
        .unwrap();
        gates.record("prs", &run).unwrap();
        gates.record("prs", &run).unwrap();
        gates.record("docs", &run).unwrap();

        let stored = gates.stored("prs").unwrap();
        assert_eq!(stored.len(), 1);
        for stored in &stored {
            gates.delete(stored).unwrap();
        }

        assert_eq!(gates.read("prs"), (vec![], vec![]));
        assert_eq!(gates.stored("prs").unwrap(), vec![]);
        assert!(gates.delete(&stored[0]).is_err());
        assert_eq!(gates.read("docs"), (vec![run], vec![]));
    }

    #[test]
    fn the_revive_lock_is_a_flock_on_reports_revive_lock_that_a_second_revive_waits_out() {
        let state = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(state.path());

        let _revive = authority.locks().revive(Duration::ZERO).unwrap();

        let file = fs::File::open(state.path().join("reports/revive.lock")).unwrap();
        assert!(crate::lock::Lock::try_take(file).unwrap().is_none());
        let refused = authority.locks().revive(Duration::ZERO).unwrap_err();
        assert!(
            format!("{refused:#}").starts_with("another revive is still running after 0s"),
            "{refused:#}"
        );
    }

    #[test]
    fn a_test_s_brief_locks_are_held_in_memory_until_dropped() {
        let authority = MemAuthority::<crate::ledger::MemLedger>::default();
        let locks = authority.locks();

        let feed = locks.feed().unwrap();

        assert!(locks.feeding().unwrap());
        let refused = locks.feed().unwrap_err();
        assert_eq!(format!("{refused:#}"), crate::brief_lock::FEED_RUNNING);
        let _after_merge = locks.after_merge(Duration::ZERO).unwrap();
        assert!(locks.after_merge(Duration::ZERO).is_err());
        drop(feed);
        assert!(!locks.feeding().unwrap());
    }

    /// The paths a process prints, deletes or hands to another, which an
    /// authority off this machine can't serve; any new caller must be added here on purpose.
    const LOCAL_PATHS_CALLERS: &[(&str, &str)] = &[
        // The handoff writer.
        ("main.rs", "run_handoff"),
        // The stop hook, whose ask names where a member writes its handoff.
        ("main.rs", "run_stop_hook"),
        // The shepherd's restart waiter, which pastes its handoff's path.
        ("main.rs", "run_shepherd_wait"),
        // The view's split pane, pinned to this state dir, and the mailbox
        // paths its warnings print.
        ("main.rs", "run_view"),
        // The state dir a shepherd's tab, opened by `start`, is pinned to.
        ("main.rs", "run_start"),
        // The mailbox paths doctor's fixes print.
        ("doctor.rs", "state_checks"),
        // The mailbox and handoff files herd remove deletes and prints.
        ("main.rs", "run_herd"),
        // The view panes revive reopens, each pinned to this state dir.
        ("main.rs", "run_revive"),
        // Restart claims, liveness locks kept on this host.
        ("main.rs", "shepherd_arming"),
        ("main.rs", "run_restart_wait"),
        // Land claims, liveness locks kept on this host.
        ("main.rs", "run_land_wait"),
        ("main.rs", "run_prompt_hook"),
        // Which sessions were asked to hand off, noted on this host.
        ("main.rs", "run_watch"),
        // `Paths.state`: the sandbox rules, the broker's request dirs and
        // the broker's restart claims; `Paths.definitions_dir`: the lead
        // sandbox's rule letting a lead read the herd definitions.
        ("herd.rs", "of"),
        // Which herds this host follows, by the folds under its state dir.
        ("sharing.rs", "read_for"),
        // The LFS lock ledger, shared by every herd on this host (D299).
        ("main.rs", "run_lock"),
        // A joined machine's outbox, which only this host sends from.
        ("main.rs", "queue_host_writes"),
        // Its definition, and the watch locks built from it.
        ("authority.rs", "local_paths"),
        ("authority.rs", "watch_locks"),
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
            strays.extend(local_paths_strays(
                &file,
                &fs::read_to_string(&path).unwrap(),
            ));
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    /// Text naming the state dir or a file in it.
    const STATE_PATHS: &[&str] = &[
        "state_dir",
        "\"ledger.json\"",
        "\"shepherd.json\"",
        "\"reports/",
        "join(\"reports\")",
        "\"handoffs/",
        "join(\"handoffs\")",
        "\"paused/",
        "join(\"paused\")",
        "\"locks/",
        "join(\"locks\")",
        "\"gates/",
        "join(\"gates\")",
        "join(\"restarts\")",
        "join(\"views\")",
        "\"handoff-asked\"",
        "\"limit-noted\"",
        "\"shepherd-limit-noted\"",
        "\"window-noted\"",
        "\"grown-noted\"",
        "\"feed.lock\"",
        // The stores' own path helpers and constructors.
        "pause::dir_in(",
        "brief_lock::dir_in(",
        "local::dir(",
        "handoff::dir(",
        "FileLedger::new(",
        "FileShepherd::new(",
        "FileHandoffs::new(",
        "FilePaused::new(",
        "FileLocks::new(",
        "FileGates::new(",
        "Mailboxes::in_state(",
        "WatchLocks::in_state(",
        // `Paths.state` and `Paths.paused`, filled from `local_paths()`,
        // and any binding's `state` or `paused` dir used as a path.
        "paths.state",
        "paths.paused",
        ".state.join(",
        ".state.display(",
        ".state.as_path(",
        ".state.to_path_buf(",
        ".paused.join(",
        ".paused.display(",
        ".paused.as_path(",
        ".paused.to_path_buf(",
    ];

    /// Modules that may name state paths: the embedded authority's stores,
    /// and the OS sandbox rules, which name the files under `Paths.state`
    /// that a sandboxed process may or may not touch.
    const STATE_PATH_MODULES: &[&str] = &[
        "authority.rs",
        "joined.rs",
        "brief_lock.rs",
        "gate_runs.rs",
        "handoff.rs",
        "ledger.rs",
        "pause.rs",
        "report.rs",
        "shepherd_resume.rs",
        "sandbox.rs",
        "worker_sandbox.rs",
    ];

    /// Functions elsewhere that may, each for the reason given. Each takes
    /// its state dir from a `local_paths()` caller.
    const STATE_PATH_CALLERS: &[(&str, &str)] = &[
        // A test's `Paths`, whose state dir is a temp dir.
        ("herd.rs", "state_dir"),
        // The allow rules this host's install added to Claude's user settings (D274).
        ("main.rs", "run_install_allows"),
        ("install_allows.rs", "record_path"),
        ("install_allows.rs", "lock_path"),
        // The authority's herd logs, journaled under this host's state dir.
        ("main.rs", "run_authority_serve"),
        ("main.rs", "elsewhere"),
        ("main.rs", "reserver"),
        // A host loop's place in each remote herd log, kept under this host's state dir.
        ("main.rs", "host_places"),
        ("main.rs", "run_host"),
        ("main.rs", "sharing_of"),
        ("share.rs", "publishing"),
        ("share.rs", "listed_now"),
        // The names granted in the herds this host publishes (D510).
        ("grants.rs", "of"),
        ("main.rs", "refuse_before_conversion"),
        // A joined machine's fold, outbox and host lock, kept under this host's state dir.
        ("main.rs", "run_members_host"),
        // Which herds this host follows, by the folds under its state dir, for a join.
        ("main.rs", "run_authority"),
        ("main.rs", "run_doctor"),
        // What the authority last said of this host's own herds.
        ("addressed.rs", "told_file"),
        // As above, for the shepherds over them.
        ("herd.rs", "shepherds"),
        // The LFS lock ledger, shared by every herd on this host (D299).
        ("feed.rs", "take_locks"),
        ("feed.rs", "release_unstarted"),
        ("feed.rs", "reap"),
        ("feed.rs", "free_locks"),
        ("feed.rs", "late_merge_candidates"),
        ("feed.rs", "ask_if_drained"),
        ("broker.rs", "free_unmerged"),
        ("broker.rs", "ask_unless_later"),
        ("host_loop/requests.rs", "reap"),
        ("broker.rs", "release"),
        ("broker.rs", "unlocked_edits"),
        ("broker.rs", "gated_member"),
        ("doctor.rs", "lfs_lock_checks"),
        ("watch.rs", "unrecorded_locks"),
        ("watch.rs", "ask_if_drained"),
        ("watch.rs", "drained_question_due"),
        ("watch.rs", "question_to_come"),
        // The cards and members waiting on an LFS lock, polled on this host.
        ("lock_wait.rs", "of"),
        ("herd/rename.rs", "left_to_human"),
        // Restart claims, liveness locks kept on this host.
        ("restart.rs", "adopt_claim"),
        ("restart.rs", "take"),
        ("restart.rs", "revive_mark"),
        ("restart.rs", "clears"),
        // The view panes open on this host, for revive to reopen.
        ("view_pane/restore.rs", "views_dir"),
        // Those views' panes, which revive must not resume a member in.
        ("revive.rs", "view_panes"),
        // Which of this host's Claude sessions were asked to hand off or
        // told of a limit, so each is told once.
        ("context.rs", "ask"),
        ("context.rs", "note_failed_limit"),
        ("context.rs", "note_unknown_model"),
        ("context.rs", "note_grown_limit"),
        ("context.rs", "shepherd_lines_from"),
        ("context.rs", "warn_failed_limit"),
        // The mailbox paths that `local_paths()` callers print, delete or hand on.
        ("doctor.rs", "state_checks"),
        ("main.rs", "run_herd"),
        ("main.rs", "run_view"),
        // The note of a shared herd's rename this host began and didn't finish.
        ("main.rs", "unlist_undefined"),
        // The removals a host on `[authority] url` began, and the stores of the
        // `Paths` it converts.
        ("main.rs", "removals_begun"),
        ("main.rs", "publish_removals"),
        // The log of this machine's own `serve`, which these ask whether it
        // runs or read while it doesn't, and the place it publishes from.
        ("main.rs", "share_on_own_serve"),
        ("main.rs", "in_own_log"),
        ("main.rs", "serve_log"),
        // The broker's restart claims and the request dirs its lead's
        // sandboxed process opens.
        ("broker.rs", "carry_out"),
        ("broker.rs", "restart"),
        ("broker.rs", "serve"),
        // The broker's land claims, liveness locks kept on this host.
        ("broker.rs", "land"),
        ("broker.rs", "requests_dir"),
        // The restart claims revive holds while it prompts a lead.
        ("revive.rs", "restart_lock"),
        ("revive.rs", "waiter_lock"),
        // A lead's watch lock, which its status reads, and the dir it is in.
        ("broker.rs", "status"),
        ("watch.rs", "in_state"),
        // The pauses' dir doctor's fix hint prints.
        ("doctor.rs", "pause_checks"),
        // `Paths` filling its dirs from `local_paths()`, and the locks dir a
        // sandboxed lead is denied.
        ("herd.rs", "of"),
        ("herd.rs", "locks_dir"),
        // `Paths`' Debug output, which shows its dirs.
        ("herd.rs", "fmt"),
        // A test's `Paths`, under temp dirs.
        ("herd.rs", "configured"),
        // The clones this host's `.claude.json` was told to trust.
        ("trust.rs", "of"),
        ("herd.rs", "locks"),
        // What an upgrade on this host left to place, in a file the human hands
        // to an agent by its path (D518).
        ("herd/upgrade/leftovers.rs", "file"),
        // Compared with the paths an answer names, whose folders are no secret.
        ("host_loop/requests.rs", "naming_nothing_private"),
    ];

    #[test]
    fn only_the_embedded_stores_and_the_sandbox_rules_name_state_paths() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for path in rust_files(&src) {
            let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
            if !STATE_PATH_MODULES.contains(&file) {
                strays.extend(state_path_strays(file, &fs::read_to_string(&path).unwrap()));
            }
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    fn state_path_strays(file: &str, text: &str) -> Vec<String> {
        let mut strays = vec![];
        let mut function = String::new();
        for (code, defined, self_is_paths) in chains_joined(text) {
            if code.ends_with("mod tests {") {
                break;
            }
            if let Some(name) = defined {
                function = name;
            }
            let allowed = STATE_PATH_CALLERS
                .iter()
                .any(|&(f, func)| f == file && func == function);
            // `local_paths()`'s callers are capped by their own test.
            let read = code.replace("local_paths().state", "local_paths()");
            let names = STATE_PATHS.iter().any(|name| read.contains(name));
            if (names || lends_a_state_dir(&read, self_is_paths)) && !allowed {
                strays.push(format!("{file}: {function}: {code}"));
            }
        }
        strays
    }

    /// The `impl` and `trait` blocks open at a point in a file, read line by
    /// line, to tell whether `self` is a `Paths` there.
    #[derive(Default)]
    struct SelfScopes {
        /// Open `{` so far.
        depth: usize,
        /// Each open block: the depth it opened at, and whether it is an impl of `Paths`.
        open: Vec<(usize, bool)>,
        /// The header read so far of a block whose `{` is still to come.
        header: Option<String>,
    }

    impl SelfScopes {
        /// Whether `self` is a `Paths` on the line whose code outside
        /// strings is `bare`: in the last block it opens, or else in the
        /// one it began in.
        fn self_is_paths(&mut self, bare: &str) -> bool {
            let mut is_paths = self.open.last().is_some_and(|&(_, paths)| paths);
            match &mut self.header {
                Some(header) => header.push(' '),
                None if opens_an_impl_or_trait(bare) => self.header = Some(String::new()),
                None => {}
            }
            for c in bare.chars() {
                match c {
                    '{' => {
                        if let Some(header) = self.header.take() {
                            is_paths = is_an_impl_of_paths(&header);
                            self.open.push((self.depth, is_paths));
                        }
                        self.depth += 1;
                    }
                    '}' => {
                        self.depth = self.depth.saturating_sub(1);
                        self.open.pop_if(|(opened_at, _)| *opened_at == self.depth);
                    }
                    _ => {
                        if let Some(header) = &mut self.header {
                            header.push(c);
                        }
                    }
                }
            }
            is_paths
        }
    }

    fn opens_an_impl_or_trait(bare: &str) -> bool {
        let mut item = bare.trim();
        if let Some(rest) = item.strip_prefix("pub") {
            let after_scope = rest.strip_prefix('(').and_then(|r| r.split_once(')'));
            item = after_scope.map_or(rest, |(_, after)| after).trim_start();
        }
        item = item.strip_prefix("unsafe ").unwrap_or(item);
        // An `impl Trait,` line is an element of a split tuple type.
        !item.ends_with(',')
            && ["impl ", "impl<", "trait "]
                .iter()
                .any(|opening| item.starts_with(opening))
    }

    /// Whether `header`, an item's text up to its `{`, is an impl whose self
    /// type is `Paths` or a reference to one, under any path.
    fn is_an_impl_of_paths(header: &str) -> bool {
        let words: Vec<&str> = header
            .split_whitespace()
            .take_while(|&word| word != "where")
            .collect();
        let self_type = words.last().map(|word| word.trim_start_matches('&'));
        !words.contains(&"trait")
            && self_type.and_then(|name| name.rsplit("::").next()) == Some("Paths")
    }

    /// Whether `code` borrows a `Paths` binding's `state` or `paused` dir,
    /// as in `read_dir(&p.state)` or `let s = &paths.state;`. A `Paths` is
    /// known by its name: `p`, `paths`, a `paths()` call, or `self` where
    /// `self_is_paths`.
    fn lends_a_state_dir(code: &str, self_is_paths: bool) -> bool {
        [".state", ".paused"].iter().any(|field| {
            code.match_indices(field).any(|(at, _)| {
                let after = &code[at + field.len()..];
                let before = code[..at]
                    .trim_end_matches(|c: char| c.is_alphanumeric() || "_.()".contains(c));
                let binding = &code[before.len()..at];
                let last = binding.rsplit('.').next().unwrap_or_default();
                let is_paths = ["p", "paths", "paths()"].contains(&last)
                    || last.ends_with("_paths()")
                    || (self_is_paths && last == "self");
                let ends = after.is_empty()
                    || [")", ",", "]", " }", ";"]
                        .iter()
                        .any(|end| after.starts_with(end));
                is_paths && ends && (before.ends_with('&') || before.ends_with("&mut "))
            })
        })
    }

    /// `text`'s lines as trimmed code without comments, each with the
    /// `.`-led lines rustfmt split its method chain onto appended, the
    /// function its first line defines, and whether `self` is a `Paths` there.
    fn chains_joined(text: &str) -> Vec<(String, Option<String>, bool)> {
        let mut comments = Comments::default();
        let mut scopes = SelfScopes::default();
        let mut lines: Vec<(String, Option<String>, bool)> = vec![];
        for line in text.lines() {
            let (code, defined) = comments.strip_naming(line);
            let self_is_paths = scopes.self_is_paths(&comments.bare);
            let code = code.trim();
            match lines.last_mut() {
                _ if code.is_empty() => {}
                Some((head, ..)) if code.starts_with('.') && !code.starts_with("..") => {
                    head.push_str(code)
                }
                _ => lines.push((code.to_string(), defined, self_is_paths)),
            }
        }
        lines
    }

    #[test]
    fn the_state_path_check_sees_a_chain_past_a_comment_on_its_links() {
        let text = "fn run_other(paths: &Paths) -> PathBuf {
    paths // the state dir
        .state
        .join(\"ledger.json\")
}
fn run_more(paths: &Paths) -> PathBuf {
    paths
        .state
        // the pauses
        .join(\"paused\")
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: run_other: paths.state.join(\"ledger.json\")",
                "main.rs: run_more: paths.state.join(\"paused\")",
            ]
        );
    }

    #[test]
    fn the_state_path_check_sees_a_chain_past_a_comment_line_before_its_links() {
        let text = "fn run_other(paths: &Paths) -> PathBuf {
    paths
        // the state dir
        .state
        .join(\"x\")
}
fn run_more(p: &Paths) {
    let x = p
        // ledger
        .join(\"ledger.json\");
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: run_other: paths.state.join(\"x\")",
                "main.rs: run_more: let x = p.join(\"ledger.json\");",
            ]
        );
    }

    #[test]
    fn the_state_path_check_catches_a_state_or_pause_dir_lent_or_read_as_a_path() {
        let text = "fn run_other(p: &Paths) {
    let entries = std::fs::read_dir(&p.state);
    let gone = p.paused.to_path_buf().exists();
    let pauses = p.paused.as_path();
}
fn run_more(p: &Paths) {
    let lent = list(&p.paused, &self.paths().state);
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: run_other: let entries = std::fs::read_dir(&p.state);",
                "main.rs: run_other: let gone = p.paused.to_path_buf().exists();",
                "main.rs: run_other: let pauses = p.paused.as_path();",
                "main.rs: run_more: let lent = list(&p.paused, &self.paths().state);",
            ]
        );
    }

    #[test]
    fn the_state_path_check_catches_a_state_dir_lent_into_a_binding_list_struct_or_take() {
        let text = "fn run_other(p: &mut Paths, paths: &Paths) {
    let s = &p.state;
    let dirs = vec![&p.paused];
    let probe = ProbeDir { dir: &paths.state };
    let gone = std::mem::take(&mut p.paused);
    let owned = take(&mut setup.paths().state, &own_paths().paused);
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: run_other: let s = &p.state;",
                "main.rs: run_other: let dirs = vec![&p.paused];",
                "main.rs: run_other: let probe = ProbeDir { dir: &paths.state };",
                "main.rs: run_other: let gone = std::mem::take(&mut p.paused);",
                "main.rs: run_other: let owned = take(&mut setup.paths().state, &own_paths().paused);",
            ]
        );
    }

    #[test]
    fn the_state_path_check_catches_a_state_dir_paths_lends_through_self() {
        let text = "impl Paths {
    fn entries(&self) -> io::Result<ReadDir> {
        std::fs::read_dir(&self.state)
    }
    pub fn pauses(&self) -> &Path {
        &self.paused
    }
}
impl From<Paths> for PathBuf {
    fn from(paths: Paths) -> PathBuf {
        own(&self.state)
    }
}
impl AsRef<Path> for Paths {
    fn as_ref(&self) -> &Path {
        &self.state
    }
}
pub(crate) trait Screen {
    fn show(&self) {
        draw(&self.state);
    }
}
impl<'a> App<'a> {
    fn draw(&self) {
        draw(&self.state);
    }
}
";

        assert_eq!(
            state_path_strays("herd.rs", text),
            [
                "herd.rs: entries: std::fs::read_dir(&self.state)",
                "herd.rs: pauses: &self.paused",
                "herd.rs: as_ref: &self.state",
            ]
        );
    }

    #[test]
    fn the_state_path_check_knows_paths_by_a_qualified_name() {
        let text = "impl crate::herd::Paths {
    fn entries(&self) -> io::Result<ReadDir> {
        std::fs::read_dir(&self.state)
    }
}
impl AsRef<Path> for crate::herd::Paths {
    fn as_ref(&self) -> &Path {
        &self.state
    }
}
impl<'a> IntoIterator for &'a super::Paths {
    fn into_iter(self) -> ReadDir {
        std::fs::read_dir(&self.paused).unwrap()
    }
}
impl From<crate::herd::Paths> for Shown {
    fn show(&self) {
        draw(&self.state);
    }
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: entries: std::fs::read_dir(&self.state)",
                "main.rs: as_ref: &self.state",
                "main.rs: into_iter: std::fs::read_dir(&self.paused).unwrap()",
            ]
        );
    }

    #[test]
    fn the_state_path_check_reads_an_impl_header_split_over_lines() {
        let text = "impl<T> Foo<T> for Paths
where
    T: Clone, // any
{
    fn entries(&self) -> io::Result<ReadDir> {
        std::fs::read_dir(&self.state)
    }
}
impl<T> Foo<T>
    for Paths
{
    fn pauses(&self) -> &Path {
        &self.paused
    }
}
impl<T> Foo<T> for Screen
where
    T: Into<Paths>,
    Shown: From<T> + Is<Paths>,
{
    fn show(&self) {
        draw(&self.state);
    }
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: entries: std::fs::read_dir(&self.state)",
                "main.rs: pauses: &self.paused",
            ]
        );
    }

    #[test]
    fn the_state_path_check_returns_to_paths_after_an_item_nested_in_its_method() {
        let text = "impl Paths {
    fn shown(&self) -> String {
        struct Shown {
            state: State,
        }
        impl Shown {
            fn draw(&self) {
                print!(\"}}}} {}\", '}');
                draw(&self.state);
            }
        }
        list(&self.state)
    }
    fn dirs(
        &self,
    ) -> (
        impl Iterator<Item = PathBuf>,
        impl Iterator<Item = PathBuf>,
    ) {
        both(&self.state, &self.paused)
    }
    fn entries(&self) -> io::Result<ReadDir> {
        std::fs::read_dir(&self.state)
    }
}
fn run_other() {
    draw(&self.state);
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: draw: list(&self.state)",
                "main.rs: dirs: both(&self.state, &self.paused)",
                "main.rs: entries: std::fs::read_dir(&self.state)",
            ]
        );
    }

    #[test]
    fn the_state_path_check_sees_an_unsafe_impl_or_trait_as_its_own_scope() {
        let text = "impl Paths {}
unsafe impl Sync for Other { fn d(&self) { draw(&self.state); } }
impl Paths {
    fn shown(&self) {
        unsafe impl Send for Other {
            fn a(&self) {
                draw(&self.state);
            }
        }
        pub(in crate::herd) unsafe trait Screen {
            fn b(&self) {
                draw(&self.state);
            }
        }
    }
}
unsafe impl Portrait for Paths {
    fn lend(&self) -> &Path {
        &self.state
    }
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            ["main.rs: lend: &self.state"]
        );
    }

    #[test]
    fn the_state_path_check_passes_other_bindings_state_and_paused_fields() {
        let text = "fn run_other(app: &App, log: &Log, req: &Request) -> Result<()> {
    let normal = matches!(&app.state, Mode::Normal);
    draw(&self.state);
    let folded = serde_json::to_string(&log.state)?;
    let s = &attempt.state;
    let held = vec![&records.paused];
    let next = Request { paused: &req.paused };
    let was = std::mem::take(&mut req.paused);
}
";

        assert_eq!(state_path_strays("main.rs", text), Vec::<String>::new());
    }

    #[test]
    fn the_state_path_check_catches_a_new_join_onto_the_state_dir() {
        let text = "fn run_other(paths: &Paths) {\n    let ledger = paths.state.join(\"ledger.json\");\n    let pauses = paths.state.join(\"paused\");\n}\n";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: run_other: let ledger = paths.state.join(\"ledger.json\");",
                "main.rs: run_other: let pauses = paths.state.join(\"paused\");",
            ]
        );
    }

    #[test]
    fn the_state_path_check_catches_a_pause_read_and_a_state_read_split_or_under_any_name() {
        let text = "fn run_other(paths: &Paths, p: &Paths, lead: &str) -> PathBuf {
    let pause = paths.paused.join(\"prs.json\");
    let fix = format!(\"fix {} by hand\", paths.paused.display());
    let lock = p.state.join(\"shepherd.json.lock\");
    let ledger = format!(\"{}/ledger.json\", p.state.display());
    paths
        .state
        .as_path()
        .join(\"broker\")
        .join(lead)
}
";

        assert_eq!(
            state_path_strays("main.rs", text),
            [
                "main.rs: run_other: let pause = paths.paused.join(\"prs.json\");",
                "main.rs: run_other: let fix = format!(\"fix {} by hand\", paths.paused.display());",
                "main.rs: run_other: let lock = p.state.join(\"shepherd.json.lock\");",
                "main.rs: run_other: let ledger = format!(\"{}/ledger.json\", p.state.display());",
                "main.rs: run_other: paths.state.as_path().join(\"broker\").join(lead)",
            ]
        );
    }

    #[test]
    fn the_state_path_check_skips_comments_but_not_strings() {
        let text = "fn run_other(paths: &Paths) {\n    /*\nfn from_env() {\n    */\n    let ledger = paths.state.join(\"ledger.json\");\n    let u = \"https://x\"; let pauses = paths.state.join(\"paused\");\n    let x = 1; // the \"ledger.json\" file\n}\n";

        assert_eq!(
            state_path_strays("herd.rs", text),
            [
                "herd.rs: run_other: let ledger = paths.state.join(\"ledger.json\");",
                "herd.rs: run_other: let u = \"https://x\"; let pauses = paths.state.join(\"paused\");",
            ]
        );
    }

    /// Text naming the herds dir or a herd's definition or prompt file in it.
    const HERD_PATHS: &[&str] = &[
        "join(\"herds\")",
        "\"herds/",
        "[\"herds\"",
        ", \"herds\"",
        "paths.herds",
        ".herds.join(",
        "}.toml\"",
        "-lead.md\"",
        "-grill.md\"",
        "-grill-batch.md\"",
    ];

    /// Modules that may name herd paths: the embedded herd definitions, and the
    /// authority's wire, whose `/v1/herds` routes and `"herds"` keys aren't files,
    /// and files that are only tests.
    const HERD_PATH_MODULES: &[&str] = &[
        "herd/files.rs",
        "serve.rs",
        "serve/phone.rs",
        "serve/phone/tests.rs",
        "host_loop/shared_answers.rs",
        "conversion_tests.rs",
    ];

    #[test]
    fn only_the_herd_definitions_name_herd_paths() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut strays = vec![];
        for path in rust_files(&src) {
            let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
            if !HERD_PATH_MODULES.contains(&file) {
                strays.extend(herd_path_strays(file, &fs::read_to_string(&path).unwrap()));
            }
        }
        assert_eq!(strays, Vec::<String>::new());
    }

    fn herd_path_strays(file: &str, text: &str) -> Vec<String> {
        let mut strays = vec![];
        let mut function = "";
        for line in text.lines() {
            if line.trim_start().ends_with("mod tests {") {
                break;
            }
            let code = line.split_once("//").map_or(line, |(code, _)| code);
            if let Some(name) = function_named(code) {
                function = name;
            }
            if !line.trim_start().starts_with("//")
                && HERD_PATHS.iter().any(|name| line.contains(name))
            {
                strays.push(format!("{file}: {function}: {}", line.trim()));
            }
        }
        strays
    }

    #[test]
    fn the_herd_path_check_catches_a_new_join_onto_the_herds_dir() {
        let text = "fn run_other(paths: &Paths, name: &str) {\n    let herds = paths.config_dir().join(\"herds\");\n    let file = herds.join(format!(\"{name}.toml\"));\n    let lead = herds.join(format!(\"{name}-lead.md\"));\n    let config = paths.config_dir().join(\"config.toml\");\n}\n";

        assert_eq!(
            herd_path_strays("main.rs", text),
            [
                "main.rs: run_other: let herds = paths.config_dir().join(\"herds\");",
                "main.rs: run_other: let file = herds.join(format!(\"{name}.toml\"));",
                "main.rs: run_other: let lead = herds.join(format!(\"{name}-lead.md\"));",
            ]
        );
    }

    fn local_paths_strays(file: &str, text: &str) -> Vec<String> {
        let mut strays = vec![];
        let mut function = String::new();
        let mut comments = Comments::default();
        for line in text.lines() {
            if line.trim_start().ends_with("mod tests {") {
                break;
            }
            let (code, defined) = comments.strip_naming(line);
            if let Some(name) = defined {
                function = name;
            }
            let allowed = LOCAL_PATHS_CALLERS
                .iter()
                .any(|&(f, func)| f == file && func == function);
            if code.contains("local_paths") && !allowed {
                strays.push(format!("{file}: {function}"));
            }
        }
        strays
    }

    /// Strips comments from a file's lines in order, keeping string
    /// literals whole, as either can span lines. `literals` holds the last
    /// line's string text, each literal on a line of its own, and `bare` its
    /// code without strings, char literals or lifetimes' quotes.
    #[derive(Default)]
    struct Comments {
        block_depth: usize,
        string: Option<Quote>,
        literals: String,
        bare: String,
        /// Open `(` and `[` outside strings and comments, over every line so far.
        depth: isize,
    }

    /// The string literal a line ends inside: an ordinary one, or a raw one
    /// closed by `"` and this many `#`.
    #[derive(Clone, Copy)]
    enum Quote {
        Cooked,
        Raw(usize),
    }

    impl Comments {
        /// `line` stripped, and the function it defines, if it began outside a string.
        fn strip_naming(&mut self, line: &str) -> (String, Option<String>) {
            let in_string = self.string.is_some();
            let code = self.strip(line);
            let defined = (!in_string)
                .then(|| function_named(&code))
                .flatten()
                .map(str::to_string);
            (code, defined)
        }

        fn strip(&mut self, line: &str) -> String {
            let chars: Vec<char> = line.chars().collect();
            let mut code = String::new();
            self.literals.clear();
            self.bare.clear();
            let mut i = 0;
            while i < chars.len() {
                let pair = (chars[i], chars.get(i + 1).copied());
                if self.block_depth > 0 {
                    i += match pair {
                        ('*', Some('/')) => {
                            self.block_depth -= 1;
                            2
                        }
                        ('/', Some('*')) => {
                            self.block_depth += 1;
                            2
                        }
                        _ => 1,
                    };
                    continue;
                }
                if let Some(quote) = self.string {
                    let len = match (quote, chars[i]) {
                        (Quote::Cooked, '\\') => 2,
                        (Quote::Cooked, '"') => {
                            self.string = None;
                            1
                        }
                        (Quote::Raw(hashes), '"') if closes_raw(&chars[i + 1..], hashes) => {
                            self.string = None;
                            1 + hashes
                        }
                        _ => 1,
                    };
                    match self.string {
                        Some(_) => self.literals.extend(&chars[i..(i + len).min(chars.len())]),
                        None => self.literals.push('\n'),
                    }
                    code.extend(&chars[i..(i + len).min(chars.len())]);
                    i += len;
                    continue;
                }
                if let Some((len, hashes)) = raw_string_opening(&chars, i) {
                    self.string = Some(Quote::Raw(hashes));
                    code.extend(&chars[i..i + len]);
                    i += len;
                    continue;
                }
                match pair {
                    ('/', Some('/')) => break,
                    ('/', Some('*')) => {
                        self.block_depth = 1;
                        i += 2;
                    }
                    ('"', _) => {
                        self.string = Some(Quote::Cooked);
                        code.push('"');
                        i += 1;
                    }
                    ('\'', _) => {
                        let len = char_literal_len(&chars[i..]);
                        code.extend(&chars[i..i + len]);
                        i += len;
                    }
                    (c, _) => {
                        match c {
                            '(' | '[' => self.depth += 1,
                            ')' | ']' => self.depth -= 1,
                            _ => {}
                        }
                        code.push(c);
                        self.bare.push(c);
                        i += 1;
                    }
                }
            }
            code
        }
    }

    /// The length and `#` count of the `r#"` or `br#"` that opens a raw
    /// string at `chars[i]`, if one does.
    fn raw_string_opening(chars: &[char], i: usize) -> Option<(usize, usize)> {
        if i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_') {
            return None;
        }
        let prefix = if chars[i..].starts_with(&['b', 'r']) {
            2
        } else if chars[i] == 'r' {
            1
        } else {
            return None;
        };
        let hashes = chars[i + prefix..]
            .iter()
            .take_while(|&&c| c == '#')
            .count();
        (chars.get(i + prefix + hashes) == Some(&'"')).then_some((prefix + hashes + 1, hashes))
    }

    fn closes_raw(after_quote: &[char], hashes: usize) -> bool {
        after_quote.len() >= hashes && after_quote[..hashes].iter().all(|&c| c == '#')
    }

    /// The length of the char literal `chars` starts with, or 1 for a
    /// lifetime's quote.
    fn char_literal_len(chars: &[char]) -> usize {
        match chars {
            ['\'', '\\', _, rest @ ..] => rest
                .iter()
                .position(|&c| c == '\'')
                .map_or(1, |end| end + 4),
            ['\'', _, '\'', ..] => 3,
            _ => 1,
        }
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

    /// The function `line` defines, when it starts with a `fn` item's
    /// qualifiers and `fn`.
    fn function_named(line: &str) -> Option<&str> {
        let mut rest = line.trim_start();
        while let Some(after) = ["pub ", "async ", "const ", "unsafe ", "extern \"C\" "]
            .iter()
            .find_map(|q| rest.strip_prefix(q))
            .or_else(|| {
                rest.strip_prefix("pub(")
                    .and_then(|r| Some(r.split_once(") ")?.1))
            })
        {
            rest = after;
        }
        let rest = rest.strip_prefix("fn ")?;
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

    #[test]
    fn the_local_paths_check_catches_a_path_form_call() {
        let text = "fn run_other() {\n    let dirs = authorities.iter().map(EmbeddedAuthority::local_paths);\n}\n";

        assert_eq!(local_paths_strays("main.rs", text), ["main.rs: run_other"]);
    }

    #[test]
    fn the_local_paths_check_catches_a_call_after_a_slash_slash_in_a_string() {
        let text = "fn run_other() {\n    let u = format!(\"https://{}\", authority.local_paths().display());\n}\n";

        assert_eq!(local_paths_strays("main.rs", text), ["main.rs: run_other"]);
    }

    #[test]
    fn a_comment_naming_an_allowed_caller_does_not_allow_a_call() {
        let text = "fn run_other() {\n    // as fn run_view does\n    let state = authority.local_paths();\n    let again = authority.local_paths(); // as fn run_view does\n}\n";

        assert_eq!(
            local_paths_strays("main.rs", text),
            ["main.rs: run_other", "main.rs: run_other"]
        );
    }

    #[test]
    fn the_local_paths_check_names_only_item_definitions() {
        assert_eq!(function_named("pub(crate) async fn go() {"), Some("go"));
        assert_eq!(function_named("    const unsafe fn k() {"), Some("k"));
        assert_eq!(function_named("let s = \"fn run_view\";"), None);
        assert_eq!(function_named("    // as fn run_view does"), None);
    }

    #[test]
    fn a_block_comment_naming_an_allowed_caller_does_not_allow_a_call() {
        let text = "fn run_other() {\n    /*\n     * as fn run_view does\n     */\n    let state = authority.local_paths();\n    /* fn run_view */ let again = authority.local_paths();\n}\n";

        assert_eq!(
            local_paths_strays("main.rs", text),
            ["main.rs: run_other", "main.rs: run_other"]
        );
    }

    #[test]
    fn a_string_naming_an_allowed_caller_does_not_allow_a_call() {
        let text = "fn run_other() {\n    let s = \"fn run_view\";\n    let state = authority.local_paths();\n}\n";

        assert_eq!(local_paths_strays("main.rs", text), ["main.rs: run_other"]);
    }

    #[test]
    fn a_line_inside_a_multi_line_string_names_no_function() {
        let text = "fn run_other() {\n    let s = \"\nfn run_view() {\";\n    let p = authority.local_paths();\n    let r = r#\"\nfn run_view() {\"#;\n    let q = authority.local_paths();\n}\n";

        assert_eq!(
            local_paths_strays("main.rs", text),
            ["main.rs: run_other"; 2]
        );
    }

    #[test]
    fn a_raw_string_cannot_hide_a_call_after_a_slash_slash_in_a_string() {
        let text = r###"fn run_other() {
    const R: &str = r#"{"a":"b "#;
    let u = "a//b"; let s = authority.local_paths();
    let p = r"C:\"; let q = "/*";
    let t = authority.local_paths();
    let b = br##"x"#"##; let v = format!("https://{}", authority.local_paths());
    let m = r#"
"#; let w = format!("https://{}", authority.local_paths());
}
"###;

        assert_eq!(
            local_paths_strays("main.rs", text),
            ["main.rs: run_other"; 4]
        );
    }

    #[test]
    fn a_comment_mentioning_local_paths_is_not_a_call() {
        let text = "fn run_other() {\n    let x = foo(); // see local_paths\n    /* local_paths\n     * local_paths\n     */ let y = \"/* \";\n    let z = 1; /* local_paths */\n    let q = ('\\'', '\"'); // local_paths\n}\n";

        assert_eq!(local_paths_strays("main.rs", text), Vec::<String>::new());
    }
}
