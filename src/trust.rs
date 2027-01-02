//! Claude Code's trust in the clones loopherd makes for workers, kept in the
//! `projects` map of the human's `.claude.json`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::herd::Paths;
use crate::lock::{BRIEF, Lock};
use crate::private_names;
use crate::replace;

/// How many times [`Trust::grant`] writes the entry before giving up on a
/// Claude that keeps rewriting the file without it.
const WRITES: usize = 5;

/// Trust given in one `.claude.json`, with loopherd's record of the paths it
/// gave it for.
pub struct Trust {
    config: PathBuf,
    /// The `CLAUDE_CONFIG_DIR` that put `config` outside the home, if one did.
    config_dir: Option<PathBuf>,
    record: PathBuf,
    /// Claude keeps no trust for the home folder, so an entry for it trusts nothing below.
    home: Option<PathBuf>,
    /// How long an entry that held must go on holding: another Claude may
    /// still save what it read before the write.
    settle: Duration,
    /// How long after an entry's removal its record is kept, for a sweep to
    /// find the entry if a Claude still exiting puts it back.
    linger: Duration,
    keys: Keys,
}

/// How a platform's Claude spells and looks up `projects` keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keys {
    Posix,
    /// Claude looks up one exact `C:/…` key, case-sensitively, but its file
    /// may hold other spellings of the dir: backslashed or another drive case.
    Windows,
}

impl Keys {
    const HOST: Keys = if cfg!(windows) {
        Keys::Windows
    } else {
        Keys::Posix
    };

    fn spelled(self, path: &str) -> String {
        match self {
            Keys::Posix => path.to_string(),
            Keys::Windows => windows_key(path),
        }
    }

    /// `key` in a form equal for every spelling Claude may have written it in.
    fn comparable(self, key: &str) -> String {
        match self {
            Keys::Posix => key.to_string(),
            Keys::Windows => windows_comparable(key),
        }
    }
}

/// Whether Claude, looking up a dir's trust as it does, finds it accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trusted {
    Yes,
    No,
    Misspelled(Misspelling),
}

/// A dir accepted only under another spelling of it or a parent, which
/// Claude doesn't look up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misspelling {
    /// The accepted spelling.
    held: String,
    /// The dir's own exact key, which Claude looks up first.
    key: String,
}

impl Misspelling {
    pub fn detail(&self) -> String {
        format!(
            "it is trusted only as {:?}, a spelling Claude doesn't look up",
            self.held
        )
    }

    /// How to have Claude write the exact key. Claude keys a dir as its cwd is
    /// spelled, and VS Code opens it as `c:\…`, so only a shell's cwd will do.
    pub fn fix(&self) -> String {
        format!(
            "from PowerShell or cmd, not VS Code, run `claude` in {}, spelled exactly so, and \
             accept: Claude must hold the key {:?}",
            self.key.replace('/', r"\"),
            self.key
        )
    }
}

/// A dir loopherd trusted, and the `.claude.json` that trust went into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub dir: String,
    pub config: PathBuf,
    /// When loopherd last removed the entry of a dir that was gone, in seconds
    /// since the epoch. A sweep's removal alone doesn't end the grant: a
    /// member's clone can be moved away and back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    removed_at: Option<u64>,
    /// When [`Trust::revoke`] ended the grant of a dir that was gone: anything
    /// made at the dir since isn't loopherd's. None while the grant stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revoked_at: Option<u64>,
}

impl Grant {
    fn standing(dir: String, config: PathBuf) -> Grant {
        Grant {
            dir,
            config,
            removed_at: None,
            revoked_at: None,
        }
    }

    /// This grant, its entry removed now.
    fn removed(self) -> Grant {
        Grant {
            removed_at: Some(epoch_secs()),
            ..self
        }
    }

    /// This grant, its entry removed now and ended, unless it already was.
    fn revoked(self) -> Grant {
        Grant {
            revoked_at: self.revoked_at.or_else(|| Some(epoch_secs())),
            ..self.removed()
        }
    }

    /// Whether the entry, missing now, was removed under `linger` ago. A
    /// removal in the future, by a clock since set back, was not.
    fn lingers(&self, linger: Duration) -> bool {
        let age = (self.removed_at).and_then(|at| epoch_secs().checked_sub(at));
        age.is_some_and(|age| age < linger.as_secs())
    }
}

fn epoch_secs() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// One entry of the record. A bare dir was recorded before grants named
/// their file; it is kept bare and taken as granted in the running file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Recorded {
    Dir(String),
    Grant(Grant),
}

impl Recorded {
    fn is_gone(&self) -> bool {
        gone(Path::new(self.dir()))
    }

    /// Whether something was made at the dir after its grant was revoked. It
    /// isn't loopherd's, as a grant there would have cleared the revoke.
    fn is_reused(&self) -> bool {
        matches!(self, Recorded::Grant(g) if g.revoked_at.is_some() && Path::new(&g.dir).exists())
    }

    /// Whether the dir loopherd trusted is no longer there, whatever is.
    fn has_ended(&self) -> bool {
        self.is_gone() || self.is_reused()
    }

    fn dir(&self) -> &str {
        match self {
            Recorded::Dir(dir) | Recorded::Grant(Grant { dir, .. }) => dir,
        }
    }

    fn config<'a>(&'a self, running: &'a Path) -> &'a Path {
        match self {
            Recorded::Dir(_) => running,
            Recorded::Grant(grant) => &grant.config,
        }
    }
}

/// [`Trust::settle`]. Unit tests run no Claude to rewrite the file, so they
/// don't wait; `grant_between` tests the rewrite.
const SETTLE: Duration = match cfg!(test) {
    true => Duration::ZERO,
    false => Duration::from_secs(1),
};

/// [`Trust::linger`]: long enough for a Claude whose tab was closed to exit,
/// however soon the next feeds come. Unit tests that need it set their own.
const LINGER: Duration = match cfg!(test) {
    true => Duration::ZERO,
    false => Duration::from_secs(600),
};

/// Why [`Trust::grant`] couldn't make trust hold.
#[derive(Debug)]
pub struct Untrusted(pub String);

impl std::fmt::Display for Untrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Untrusted {}

impl Trust {
    pub fn of(paths: &Paths) -> Trust {
        Trust {
            config: paths.claude_json.clone(),
            config_dir: paths.claude_config_dir.clone(),
            record: paths.state.join("trusted.json"),
            home: Some(paths.home.clone()),
            settle: SETTLE,
            linger: LINGER,
            keys: Keys::HOST,
        }
    }

    /// The environment a Claude started in a trusted dir needs to read the
    /// `.claude.json` its trust was written to: herdr starts a pane's shell
    /// with the herdr server's environment, not loopherd's.
    pub fn pane_env(&self) -> Result<Vec<(&'static str, &str)>> {
        let Some(dir) = &self.config_dir else {
            return Ok(vec![]);
        };
        let dir = dir.to_str().with_context(|| {
            format!(
                "CLAUDE_CONFIG_DIR {} can't be passed to herdr: it isn't UTF-8",
                dir.display()
            )
        })?;
        Ok(vec![("CLAUDE_CONFIG_DIR", dir)])
    }

    /// Where a Claude given [`Trust::pane_env`] keeps its sessions: the
    /// `CLAUDE_CONFIG_DIR` passed, else `~/.claude`.
    pub fn session_dir(&self) -> Option<PathBuf> {
        let home = || Some(self.home.as_ref()?.join(".claude"));
        self.config_dir.clone().or_else(home)
    }

    /// [`Trust::of`] [`Paths::under`] `root`.
    #[cfg(test)]
    pub fn under(root: &Path) -> Trust {
        Trust {
            config: root.join("claude.json"),
            config_dir: None,
            record: root.join("trusted.json"),
            home: None,
            settle: Duration::ZERO,
            linger: Duration::ZERO,
            keys: Keys::HOST,
        }
    }

    /// This trust reading and writing keys as Windows' Claude does, on any host.
    #[cfg(test)]
    pub fn with_windows_keys(self) -> Trust {
        Trust {
            keys: Keys::Windows,
            ..self
        }
    }

    /// Marks `dir` trusted, so Claude started there asks nothing, and records
    /// it first so [`Trust::revoke`] can find it. Claude rewrites the file
    /// whole and takes no lock, so the entry is read back and rewritten until
    /// it holds. A record of `dir` naming no file gives way to this one when
    /// the file already trusts `dir`, as that trust is then the record's own.
    /// Fails with [`Untrusted`] when it can't be written or never holds.
    pub fn grant(&self, dir: &Path) -> Result<()> {
        self.grant_between(dir, &|| {})
    }

    /// [`Trust::grant`], running `between` after each write, as a concurrent
    /// writer would.
    fn grant_between(&self, dir: &Path, between: &dyn Fn()) -> Result<()> {
        let shown = private_names::path(dir);
        let why = match self.write_until_held(dir, between) {
            Ok(true) => return Ok(()),
            Ok(false) => format!(
                "its trust in {shown} didn't hold in {}: something rewrote it {WRITES} times",
                private_names::path(&self.config)
            ),
            Err(e) => format!("its trust in {shown} can't be written: {e:#}"),
        };
        Err(Untrusted(why).into())
    }

    fn write_until_held(&self, dir: &Path, between: &dyn Fn()) -> Result<bool> {
        let key = self.key(dir)?;
        let _record = self.lock_record()?;
        let _config = lock(&self.config)?;
        let mut recorded = self.recorded()?;
        let comparable = |k: &str| self.keys.comparable(k);
        let same = recorded.iter_mut().find_map(|r| match r {
            Recorded::Grant(g)
                if comparable(&g.dir) == comparable(&key) && g.config == self.config =>
            {
                Some(g)
            }
            _ => None,
        });
        if let Some(grant) = same {
            let ended = grant.removed_at.take().is_some() | grant.revoked_at.take().is_some();
            if ended {
                self.write_record(&recorded)?;
            }
        } else {
            let of_dir = |r: &Recorded| comparable(r.dir()) == comparable(&key);
            if recorded.iter().any(of_dir)
                && !self.regranted(&recorded, &key)
                && self.accepts_a_spelling(&key)?
            {
                recorded.retain(|r| !of_dir(r));
            }
            let grant = Grant::standing(key.clone(), self.config.clone());
            recorded.push(Recorded::Grant(grant));
            self.write_record(&recorded)?;
        }
        for _ in 0..WRITES {
            let mut config = read_config(&self.config)?;
            let projects = object_at(&mut config, "projects", "projects")?;
            let entry = object_at(projects, &key, &private_names::path(Path::new(&key)))?;
            entry["hasTrustDialogAccepted"] = Value::Bool(true);
            write_json(&self.config, &config)?;
            between();
            if !self.holds(&key)? {
                continue;
            }
            std::thread::sleep(self.settle);
            if self.holds(&key)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether Claude, looking up `dir` under its exact key, finds its folder trust accepted:
    /// Claude trusts a dir under any folder it trusts but the home folder.
    pub fn trusts(&self, dir: &Path) -> Result<Trusted> {
        let config = read_config(&self.config)?;
        let home = (self.home.as_deref()).and_then(|home| self.key(home).ok());
        Ok(lookup(&config, &self.key(dir)?, home.as_deref(), self.keys))
    }

    /// Removes `dir`'s whole `projects` entry, from each file it was granted
    /// in, and loopherd's record of it, when loopherd recorded it; any other
    /// entry is the human's, left alone. The record of a `dir` that is gone is
    /// kept, marked revoked, for [`Trust::forget_gone`]: a Claude still exiting
    /// can put the entry back. Revoking again leaves what was made there since
    /// alone, as that does. A record naming no file is kept as it is, for a
    /// sweep under its own, unless the running file held its own entry.
    pub fn revoke(&self, dir: &Path) -> Result<()> {
        let key = self.key(dir)?;
        if !self.record.exists() {
            return Ok(());
        }
        let _lock = self.lock_record()?;
        let recorded = self.recorded()?;
        // A record from before keys were made comparable may be spelled otherwise.
        let comparable = |k: &str| self.keys.comparable(k);
        let of_dir = |r: &Recorded| comparable(r.dir()) == comparable(&key);
        let mut in_running = false;
        let mut not_ours = vec![];
        for file in self.configs(recorded.iter().filter(|r| of_dir(r))) {
            let revoked_at = self.revoked_at(&recorded, &key, &file);
            let entry = remove_entries(&file, &[(&key, revoked_at)], self.keys)?[0];
            in_running |= entry == Entry::Removed && file == self.config;
            if entry == Entry::NotOurs {
                not_ours.push(file);
            }
        }
        let own_entry = in_running && !self.regranted(&recorded, &key);
        let is_gone = gone(Path::new(&key));
        let kept: Vec<Recorded> = (recorded.iter())
            .filter_map(|r| {
                if !of_dir(r) || matches!(r, Recorded::Dir(_)) && !own_entry {
                    return Some(r.clone());
                }
                let grant = match r {
                    Recorded::Grant(g) => g.clone(),
                    Recorded::Dir(dir) => Grant::standing(dir.clone(), self.config.clone()),
                };
                let ended = is_gone || grant.revoked_at.is_some();
                let kept = ended && !not_ours.contains(&grant.config);
                kept.then(|| Recorded::Grant(grant.revoked()))
            })
            .collect();
        if kept == recorded {
            return Ok(());
        }
        self.write_record(&kept)
    }

    /// Removes the whole `projects` entry of each recorded dir that is gone,
    /// from the file it was granted in, and the record of one whose entry was
    /// already gone, once [`Trust::linger`] has passed since loopherd removed
    /// it: a Claude saving what it read earlier can put an entry back, for a
    /// later call to remove. Something still exiting can remake a revoked dir
    /// too, so one that is there again is treated the same. The record of a
    /// revoked grant is dropped, and the entry left alone, once the entry isn't
    /// loopherd's by [`is_ours`]. A file is written only when it held
    /// such an entry. A record naming no file is never dropped on a miss, as
    /// its entry may be in another file; one whose own entry is found is named.
    pub fn forget_gone(&self) -> Result<()> {
        if !self.record.exists() {
            return Ok(());
        }
        let _lock = self.lock_record()?;
        let recorded = self.recorded()?;
        let ended_at: Vec<usize> = (0..recorded.len())
            .filter(|&i| recorded[i].has_ended())
            .collect();
        let mut found: Vec<Option<Entry>> = vec![None; recorded.len()];
        let mut failed = None;
        for file in self.configs(ended_at.iter().map(|&i| &recorded[i])) {
            let at: Vec<usize> = (ended_at.iter().copied())
                .filter(|&i| recorded[i].config(&self.config) == file)
                .collect();
            let dirs: Vec<(&str, Option<u64>)> = (at.iter())
                .map(|&i| recorded[i].dir())
                .map(|dir| (dir, self.revoked_at(&recorded, dir, &file)))
                .collect();
            match remove_entries(&file, &dirs, self.keys) {
                Ok(removed) => at
                    .iter()
                    .zip(removed)
                    .for_each(|(&i, r)| found[i] = Some(r)),
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        let kept: Vec<Recorded> = (recorded.iter().zip(found))
            .filter_map(|(r, found)| match (r, found) {
                (Recorded::Grant(_), Some(Entry::NotOurs)) => None,
                (Recorded::Grant(g), Some(Entry::Missing)) if !g.lingers(self.linger) => None,
                (Recorded::Grant(g), Some(Entry::Removed)) => {
                    Some(Recorded::Grant(g.clone().removed()))
                }
                (Recorded::Dir(dir), Some(Entry::Removed)) if !self.regranted(&recorded, dir) => {
                    let grant = Grant::standing(dir.clone(), self.config.clone());
                    Some(Recorded::Grant(grant.removed()))
                }
                _ => Some(r.clone()),
            })
            .collect();
        if kept != recorded {
            self.write_record(&kept)?;
        }
        failed.map_or(Ok(()), Err)
    }

    /// Whether a grant naming its file is recorded for `dir`: an entry found
    /// for it may then be that grant's, not a record's naming no file. Any
    /// file counts, as one file can be named by several paths.
    fn regranted(&self, recorded: &[Recorded], dir: &str) -> bool {
        let dir = self.keys.comparable(dir);
        recorded
            .iter()
            .any(|r| matches!(r, Recorded::Grant(g) if self.keys.comparable(&g.dir) == dir))
    }

    /// When the grant of `dir` in `file` was revoked, if it was.
    fn revoked_at(&self, recorded: &[Recorded], dir: &str, file: &Path) -> Option<u64> {
        let dir = self.keys.comparable(dir);
        recorded.iter().find_map(|r| match r {
            Recorded::Grant(g) if g.config == file && self.keys.comparable(&g.dir) == dir => {
                g.revoked_at
            }
            _ => None,
        })
    }

    /// Each recorded dir that is gone, or remade since its revoke, while the
    /// entry [`Trust::forget_gone`] would remove remains in the file it was
    /// granted in, named by its `projects` key.
    pub fn left_behind(&self) -> Result<Vec<Grant>> {
        let recorded = self.recorded()?;
        let ended: Vec<&Recorded> = recorded.iter().filter(|r| r.has_ended()).collect();
        let mut left = vec![];
        for file in self.configs(ended.iter().copied()) {
            let config = read_config(&file)?;
            let Some(projects) = config["projects"].as_object() else {
                continue;
            };
            left.extend(
                (ended.iter())
                    .filter(|r| r.config(&self.config) == file)
                    .flat_map(|r| {
                        let revoked_at = self.revoked_at(&recorded, r.dir(), &file);
                        let mut keys = entry_keys(projects, r.dir(), self.keys);
                        keys.retain(|key| is_ours(&projects[key], r.dir(), revoked_at));
                        keys
                    })
                    .map(|dir| Grant::standing(dir, file.clone())),
            );
        }
        Ok(left)
    }

    /// Whether the running file accepts `key` under any spelling.
    fn accepts_a_spelling(&self, key: &str) -> Result<bool> {
        let config = read_config(&self.config)?;
        Ok(config["projects"].as_object().is_some_and(|projects| {
            (entry_keys(projects, key, self.keys).iter()).any(|k| accepted(&config, k))
        }))
    }

    /// Whether the exact `key` Claude reads is accepted.
    fn holds(&self, key: &str) -> Result<bool> {
        Ok(accepted(&read_config(&self.config)?, key))
    }

    fn key(&self, dir: &Path) -> Result<String> {
        key(dir, self.keys)
    }

    fn recorded(&self) -> Result<Vec<Recorded>> {
        let Some(value) = read_json(&self.record)? else {
            return Ok(vec![]);
        };
        serde_json::from_value(value)
            .with_context(|| format!("read {}", private_names::path(&self.record)))
    }

    /// Each distinct file `recorded` went into, in the order first named.
    fn configs<'a>(&self, recorded: impl Iterator<Item = &'a Recorded>) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = vec![];
        for r in recorded {
            let file = r.config(&self.config);
            if !files.iter().any(|f| f == file) {
                files.push(file.to_path_buf());
            }
        }
        files
    }

    fn write_record(&self, recorded: &[Recorded]) -> Result<()> {
        write_json(&self.record, &serde_json::to_value(recorded)?)
    }

    /// Serializes every loopherd keeping this record, whichever
    /// `.claude.json` each reads. Taken before any [`lock`].
    fn lock_record(&self) -> Result<Lock> {
        lock_file(&self.record.with_file_name(".trusted.lock"))
    }
}

/// What [`remove_entries`] did about one dir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Removed,
    Missing,
    /// Left alone, by [`is_ours`].
    NotOurs,
}

/// Whether `entry` is of a session started after `revoked_at`, so not one that
/// a Claude exiting at the revoke saved: Claude notes the session's start in
/// the entry as the session ends. One that notes none can't be told.
fn started_since(entry: &Value, revoked_at: Option<u64>) -> bool {
    let started_ms = entry["lastStartTime"].as_f64();
    (revoked_at.zip(started_ms)).is_some_and(|(at, ms)| ms >= (at + 1) as f64 * 1000.0)
}

/// Whether `entry` was made by [`Trust::grant`] or is a late save of that,
/// not the human's since `revoked_at`. While `dir` is gone, any entry is that
/// but one [`started_since`]. With `dir` there again it must be shown: a
/// Claude exiting after its entry was removed saves one that isn't accepted,
/// with its start, before the revoke, and a graceful shutdown. An accepted one
/// may be the human's, whatever else it holds.
fn is_ours(entry: &Value, dir: &str, revoked_at: Option<u64>) -> bool {
    let remade = revoked_at.is_some() && !gone(Path::new(dir));
    let saved_at_exit = entry["hasTrustDialogAccepted"] == false
        && entry["lastStartTime"].is_number()
        && entry["lastGracefulShutdown"] == true;
    !started_since(entry, revoked_at) && (!remade || saved_at_exit)
}

/// Removes the entries of `dirs`, each with when its grant was revoked, from
/// `file`, under every spelling, writing it only when it removes one, and says
/// what it did for each. A file that no longer exists holds none and is not
/// made again.
fn remove_entries(file: &Path, dirs: &[(&str, Option<u64>)], keys: Keys) -> Result<Vec<Entry>> {
    if gone(file) {
        return Ok(vec![Entry::Missing; dirs.len()]);
    }
    let _lock = lock(file)?;
    let mut config = read_config(file)?;
    let Some(projects) = config.get_mut("projects").and_then(Value::as_object_mut) else {
        return Ok(vec![Entry::Missing; dirs.len()]);
    };
    let mut ours: Vec<String> = vec![];
    let entries = (dirs.iter())
        .map(|&(dir, revoked_at)| {
            let (theirs, own): (Vec<String>, Vec<String>) = entry_keys(projects, dir, keys)
                .into_iter()
                .partition(|key| !is_ours(&projects[key], dir, revoked_at));
            let entry = match (theirs.is_empty(), own.is_empty()) {
                (false, _) => Entry::NotOurs,
                (true, false) => Entry::Removed,
                (true, true) => Entry::Missing,
            };
            ours.extend(own);
            entry
        })
        .collect();
    for key in &ours {
        projects.remove(key);
    }
    if !ours.is_empty() {
        write_json(file, &config)?;
    }
    Ok(entries)
}

fn read_config(file: &Path) -> Result<Value> {
    Ok(read_json(file)?.unwrap_or_else(|| Value::Object(Map::new())))
}

/// Serializes every loopherd writing `config`, a `.claude.json`, whatever
/// its state dir; Claude's own writes aren't stopped by it.
fn lock(config: &Path) -> Result<Lock> {
    lock_file(&config.with_file_name(".loopherd-trust.lock"))
}

fn lock_file(file: &Path) -> Result<Lock> {
    let shown = private_names::path(file);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("create {}", private_names::path(dir)))?;
    }
    let opened = crate::lock::open(file).with_context(|| format!("open {shown}"))?;
    Lock::wait(opened, BRIEF).with_context(|| format!("lock {shown}"))
}

/// The trust dialog's yes option in each wording Claude Code 2.1 has shown
/// it; a longer one such as `… this folder and its repository` starts with one.
const TRUST_OPTIONS: [&str; 3] = [
    "Yes, I trust this folder",
    "Yes, I trust this repository",
    "Yes, trust every listed worktree",
];

/// The yes option of Claude Code 1.0.x's trust dialog, matched only whole:
/// a question or prompt may offer a longer one.
const OLD_TRUST_OPTION: &str = "Yes, proceed";

/// How the no option beside one of [`TRUST_OPTIONS`] starts, besides a whole `No, exit`.
const NO_CONTINUING: &str = "No, continue without";

/// What the trust dialog shows in place of yes in a pane too short for it.
const TOO_SHORT: &str = "To trust this folder, first make the window taller";

/// The trust dialog's last line, above the path a short pane scrolls it to.
const FOOTER: &str = "enter to confirm \u{b7} esc to cancel";

/// [`FOOTER`] without its cancel hint, which no captured Claude has drawn.
const SHORT_FOOTER: &str = "enter to confirm";

/// Whether `screen` shows Claude's dialog asking to trust its folder: its
/// own lines, below the screen's last horizontal rule, so the phrase
/// quoted in a transcript or another prompt's content doesn't count.
pub fn dialog_showing(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().collect();
    let below_rule = lines.iter().rposition(|l| is_rule(l)).map_or(0, |i| i + 1);
    let mut options: Vec<&str> = lines[below_rule..].iter().map(|l| option(l)).collect();
    while options.last() == Some(&"") {
        options.pop();
    }
    let shown =
        |labels: &[&str]| (0..options.len()).any(|i| starts_with_one(&options[i..], labels));
    // A pane too short for the whole dialog scrolls it, its path last.
    let scrolled = (options.iter().rposition(|o| o.starts_with("Trusting: "))).is_some_and(|i| {
        options[i..].iter().all(|o| !o.is_empty()) && ends_in_footer(&lines[..below_rule + i])
    });
    let exits = options.contains(&"No, exit");
    let options_shown = (shown(&TRUST_OPTIONS) && (exits || shown(&[NO_CONTINUING])))
        || (options.contains(&OLD_TRUST_OPTION) && exits);
    options_shown || scrolled || shown(&[TOO_SHORT])
}

/// Whether `above`, all the screen shows over the dialog's scrolled path, ends
/// in the dialog's footer, or is as much of the footer as the pane has room for.
/// The short footer counts only as the whole last line, as other text may end in it.
fn ends_in_footer(above: &[&str]) -> bool {
    if above.last().is_some_and(|l| l.trim() == SHORT_FOOTER) {
        return true;
    }
    let above: Vec<&str> = above.iter().flat_map(|l| l.split_whitespace()).collect();
    let footer: Vec<&str> = FOOTER.split_whitespace().collect();
    above.ends_with(&footer) || footer.ends_with(&above)
}

/// Whether `lines` start with one of `labels`, wrapped onto as many lines as
/// a narrow pane needs.
fn starts_with_one(lines: &[&str], labels: &[&str]) -> bool {
    let mut text = String::new();
    for line in lines.iter().take_while(|l| !l.is_empty()) {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(line);
        let shows = |label: &&str| {
            text.strip_prefix(*label)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        };
        if labels.iter().any(shows) {
            return true;
        }
        let wraps = |label: &&str| {
            label
                .strip_prefix(text.as_str())
                .is_some_and(|rest| rest.starts_with(' '))
        };
        if !labels.iter().any(wraps) {
            return false;
        }
    }
    false
}

fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.chars().count() >= 3 && line.chars().all(|c| c == '─')
}

/// `line` as a dialog option's text: without its box edges, `❯` cursor and `N.` number.
fn option(line: &str) -> &str {
    let line = line.trim().trim_matches('│').trim();
    let line = line.strip_prefix('❯').unwrap_or(line).trim_start();
    let unnumbered = line.trim_start_matches(|c: char| c.is_ascii_digit());
    match unnumbered.strip_prefix('.') {
        Some(rest) if unnumbered.len() < line.len() => rest.trim(),
        _ => line.trim_end(),
    }
}

/// Whether `path` no longer exists. One that can't be checked counts as there.
fn gone(path: &Path) -> bool {
    path.try_exists().is_ok_and(|exists| !exists)
}

/// The `projects` key Claude uses for `dir`: its real path, through any
/// symlink. A dir already removed is named through its parent's real path.
fn key(dir: &Path, keys: Keys) -> Result<String> {
    let dir = std::path::absolute(dir).with_context(|| private_names::path(dir))?;
    let real = dir.canonicalize().ok().or_else(|| {
        let parent = dir.parent()?.canonicalize().ok()?;
        Some(parent.join(dir.file_name()?))
    });
    let dir = real.unwrap_or(dir);
    let key = dir
        .to_str()
        .with_context(|| format!("{} is not UTF-8", private_names::path(&dir)))?;
    Ok(keys.spelled(key))
}

/// A Windows path as Claude writes it: without the `\\?\` prefix
/// `canonicalize` adds, and with forward slashes.
fn windows_key(path: &str) -> String {
    let path = match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => rest.to_string(),
        },
        None => path.to_string(),
    };
    path.replace('\\', "/")
}

/// A Windows key with either slash and either drive-letter case made one.
fn windows_comparable(key: &str) -> String {
    let mut key = windows_key(key);
    if key.as_bytes().get(1) == Some(&b':') {
        key[..1].make_ascii_uppercase();
    }
    key
}

/// Every key in `projects` naming the same dir as `key`, however it's spelled.
fn entry_keys(projects: &Map<String, Value>, key: &str, keys: Keys) -> Vec<String> {
    let wanted = keys.comparable(key);
    (projects.keys())
        .filter(|k| keys.comparable(k) == wanted)
        .cloned()
        .collect()
}

/// Whether `config` holds accepted trust under exactly `key`.
fn accepted(config: &Value, key: &str) -> bool {
    config["projects"][key]["hasTrustDialogAccepted"] == Value::Bool(true)
}

/// Claude's lookup of `dir`'s trust: the exact key of it or a parent other
/// than `home`. When that finds none, names an accepted other spelling, on
/// Windows in any case of the whole path: broader than [`entry_keys`], whose
/// matches get deleted.
fn lookup(config: &Value, dir: &str, home: Option<&str>, keys: Keys) -> Trusted {
    let home = home.map(|home| keys.comparable(home));
    let looked_up: Vec<&str> = (Path::new(dir).ancestors())
        .filter_map(Path::to_str)
        .filter(|dir| home.as_deref() != Some(keys.comparable(dir).as_str()))
        .collect();
    if looked_up.iter().any(|dir| accepted(config, dir)) {
        return Trusted::Yes;
    }
    let Some(projects) = config["projects"].as_object() else {
        return Trusted::No;
    };
    let same = |k: &str, dir: &str| match keys {
        Keys::Posix => k == dir,
        Keys::Windows => windows_key(k).eq_ignore_ascii_case(&windows_key(dir)),
    };
    (looked_up.iter())
        .flat_map(|dir| projects.keys().filter(move |k| same(k, dir)))
        .find(|spelling| accepted(config, spelling))
        .map_or(Trusted::No, |held| {
            Trusted::Misspelled(Misspelling {
                held: held.clone(),
                key: dir.to_string(),
            })
        })
}

/// `value[key]` as an object, made one when missing; an error calls it `shown`.
fn object_at<'a>(value: &'a mut Value, key: &str, shown: &str) -> Result<&'a mut Value> {
    let object = value
        .as_object_mut()
        .with_context(|| format!("expected an object holding {shown:?}"))?;
    let entry = object
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        bail!("{shown:?} isn't an object");
    }
    Ok(entry)
}

fn read_json(file: &Path) -> Result<Option<Value>> {
    let shown = private_names::path(file);
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("parse {shown}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {shown}")),
    }
}

/// Writes `value` to a temp file beside `file`, with `file`'s permissions,
/// then renames it over `file`, so no reader sees it half written.
fn write_json(file: &Path, value: &Value) -> Result<()> {
    let shown = private_names::path(file);
    // A symlinked file, as from a dotfiles repo, is written through, not replaced.
    let target = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let dir = target
        .parent()
        .with_context(|| format!("{shown} has no parent"))?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", private_names::path(dir)))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // Not `tempfile_in`, whose error names the temp file's path, which no mark cuts.
    let temp = tempfile::Builder::new()
        .prefix(".loopherd-")
        .make_in(dir, |path| options.open(path))
        .with_context(|| format!("write beside {shown}"))?;
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    std::fs::write(temp.path(), text).with_context(|| format!("write {shown}"))?;
    if let Ok(meta) = std::fs::metadata(&target) {
        std::fs::set_permissions(temp.path(), meta.permissions())
            .with_context(|| format!("copy {shown}'s permissions"))?;
    }
    replace::persist(temp.into_temp_path(), &target).with_context(|| format!("replace {shown}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn trust(root: &Path) -> Trust {
        Trust::under(root)
    }

    fn dirs(recorded: &[Recorded]) -> Vec<&str> {
        recorded.iter().map(Recorded::dir).collect()
    }

    fn config(root: &Path) -> Value {
        read_json(&Paths::under(root).claude_json).unwrap().unwrap()
    }

    #[test]
    fn an_answer_names_no_private_folder_a_claude_config_is_in() {
        let root = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let dir = root.path().join("topsecret");
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join(".claude.json");
        std::fs::write(&config, "not json").unwrap();
        // Neither can be written: one's folder is a file, the other is a folder.
        let (beside, folder) = (config.join("x/y.json"), dir.join("z.json"));
        std::fs::create_dir(&folder).unwrap();

        let said = private_names::answering(&answer, || {
            let failed = [
                read_json(&config).map(drop),
                read_json(&folder).map(drop),
                write_json(&beside, &Value::Null),
                write_json(&folder, &Value::Null),
                lock_file(&beside).map(drop),
                lock_file(&folder).map(drop),
            ];
            failed.map(|failed| format!("{:#}", failed.unwrap_err()))
        });

        for said in said {
            assert!(said.contains("/[private]/"), "{said}");
            assert!(!said.contains("topsecret"), "{said}");
        }
    }

    #[test]
    fn an_answer_names_no_private_folder_a_clone_that_cant_be_trusted_is_in() {
        let root = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let dir = root.path().join("topsecret/pr");
        std::fs::create_dir_all(&dir).unwrap();
        let config = root.path().join("topsecret/claude.json");
        let trust = Trust {
            config: config.clone(),
            ..trust(root.path())
        };
        let here = format!("{} can't be written: ", dir.display());
        let cut = here.replace("topsecret", "[private]");
        let key = dir.to_str().unwrap();
        let not_an_entry = serde_json::json!({"projects": {key: 1}}).to_string();

        for broken in ["not json", "1", not_an_entry.as_str()] {
            std::fs::write(&config, broken).unwrap();
            let refused = || trust.grant(&dir).unwrap_err().to_string();
            let answered = private_names::answering(&answer, refused);
            assert!(answered.contains(&cut), "{answered}");
            assert!(!answered.contains("topsecret"), "{answered}");
            let said = refused();
            assert!(said.contains(&here), "{said}");
        }

        use std::os::unix::ffi::OsStrExt;
        let unspelled = dir.join(std::ffi::OsStr::from_bytes(b"\xff"));
        let said =
            private_names::answering(&answer, || trust.grant(&unspelled).unwrap_err().to_string());
        assert!(said.ends_with(" is not UTF-8"), "{said}");
        assert!(!said.contains("topsecret"), "{said}");

        std::fs::write(&config, "{}").unwrap();
        let rewritten = || std::fs::write(&config, "{}").unwrap();
        let lost = private_names::answering(&answer, || {
            trust
                .grant_between(&dir, &rewritten)
                .unwrap_err()
                .to_string()
        });
        assert!(lost.contains("/[private]/pr didn't hold in "), "{lost}");
        assert!(lost.contains("/[private]/claude.json: "), "{lost}");
        assert!(!lost.contains("topsecret"), "{lost}");
    }

    #[test]
    fn an_answer_names_no_private_folder_a_claude_config_cant_be_written_in() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let clone = root.path().join("pr");
        let folder = root.path().join("topsecret");
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let plain = folder.join(".claude.json");
        std::fs::write(&plain, "{}").unwrap();
        // An earlier grant left its lock file, so only the temp file can't be made.
        std::fs::write(folder.join(".loopherd-trust.lock"), "").unwrap();
        let linked = root.path().join("linked.json");
        std::os::unix::fs::symlink(&plain, &linked).unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        mode(0o500);
        let said = [&plain, &linked].map(|config| {
            let trust = Trust {
                config: config.clone(),
                ..trust(root.path())
            };
            private_names::answering(&answer, || trust.grant(&clone).unwrap_err().to_string())
        });
        mode(0o700);

        let root = root.path().display();
        let why = |config: &str| {
            format!(
                "its trust in {root}/pr can't be written: write beside {root}/{config}: \
                 Permission denied (os error 13)"
            )
        };
        assert_eq!(said, [why("[private]/.claude.json"), why("linked.json")]);
    }

    #[test]
    fn an_answer_names_no_private_folder_a_trust_lock_that_isnt_a_plain_file_is_in() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let folder = root.path().join("topsecret");
        std::fs::create_dir(&folder).unwrap();
        let lock = folder.join(".loopherd-trust.lock");
        let fifo = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid C string.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let trust = Trust {
            config: folder.join("claude.json"),
            ..trust(root.path())
        };

        let refused = || trust.grant(root.path()).unwrap_err().to_string();
        let answered = private_names::answering(&answer, refused);

        let cut = "/[private]/.loopherd-trust.lock isn't a plain file";
        assert!(answered.ends_with(cut), "{answered}");
        assert!(!answered.contains("topsecret"), "{answered}");
    }

    #[test]
    fn granting_marks_the_dir_trusted_keeping_the_rest_of_the_file() {
        let root = tempfile::tempdir().unwrap();
        let file = Paths::under(root.path()).claude_json;
        std::fs::write(
            &file,
            r#"{"numStartups": 3, "projects": {"/w/a": {"allowedTools": ["x"]}}}"#,
        )
        .unwrap();

        trust(root.path()).grant(Path::new("/w/a")).unwrap();

        let config = config(root.path());
        assert_eq!(config["numStartups"], 3);
        assert_eq!(config["projects"]["/w/a"]["allowedTools"][0], "x");
        assert_eq!(config["projects"]["/w/a"]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn granting_creates_the_file_when_claude_has_none_yet() {
        let root = tempfile::tempdir().unwrap();

        trust(root.path()).grant(Path::new("/w/a")).unwrap();

        assert_eq!(
            config(root.path())["projects"]["/w/a"]["hasTrustDialogAccepted"],
            true
        );
    }

    #[test]
    fn grants_from_loopherds_with_their_own_state_dirs_keep_each_others_entries() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join(".claude.json");
        let trusts: Vec<Trust> = (0..8)
            .map(|n| Trust {
                config: config.clone(),
                config_dir: None,
                record: root.path().join(format!("state-{n}/trusted.json")),
                home: None,
                settle: Duration::ZERO,
                linger: Duration::ZERO,
                keys: Keys::HOST,
            })
            .collect();

        std::thread::scope(|scope| {
            for (n, trust) in trusts.iter().enumerate() {
                scope.spawn(move || trust.grant(Path::new(&format!("/w/{n}"))).unwrap());
            }
        });

        let config = read_json(&config).unwrap().unwrap();
        for n in 0..8 {
            let key = format!("/w/{n}");
            assert_eq!(
                config["projects"][&key]["hasTrustDialogAccepted"], true,
                "{key}"
            );
        }
    }

    #[test]
    fn a_grant_dropped_by_a_concurrent_writer_is_written_again() {
        let root = tempfile::tempdir().unwrap();
        let file = Paths::under(root.path()).claude_json;
        let drops = Cell::new(2);
        let claude = || {
            if drops.get() > 0 {
                drops.set(drops.get() - 1);
                std::fs::write(&file, r#"{"projects": {}}"#).unwrap();
            }
        };

        trust(root.path())
            .grant_between(Path::new("/w/a"), &claude)
            .unwrap();

        assert_eq!(drops.get(), 0);
        assert_eq!(
            config(root.path())["projects"]["/w/a"]["hasTrustDialogAccepted"],
            true
        );
    }

    #[test]
    fn a_grant_a_concurrent_writer_always_drops_fails_untrusted_and_stays_recorded() {
        let root = tempfile::tempdir().unwrap();
        let file = Paths::under(root.path()).claude_json;
        let claude = || std::fs::write(&file, r#"{"projects": {}}"#).unwrap();

        let err = trust(root.path())
            .grant_between(Path::new("/w/a"), &claude)
            .unwrap_err();

        assert!(err.downcast_ref::<Untrusted>().is_some(), "{err:#}");
        assert!(format!("{err:#}").contains("/w/a"), "{err:#}");
        let recorded = trust(root.path()).recorded().unwrap();
        assert_eq!(dirs(&recorded), ["/w/a"]);
    }

    #[test]
    fn a_grant_into_a_file_that_isnt_json_fails_untrusted_leaving_it() {
        let root = tempfile::tempdir().unwrap();
        let file = Paths::under(root.path()).claude_json;
        std::fs::write(&file, "not json").unwrap();

        let err = trust(root.path()).grant(Path::new("/w/a")).unwrap_err();

        assert!(err.downcast_ref::<Untrusted>().is_some(), "{err:#}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not json");
    }

    #[test]
    fn revoking_removes_a_granted_dirs_whole_entry_and_its_record() {
        let root = tempfile::tempdir().unwrap();
        let trust = trust(root.path());
        let (a, b) = (clone_in(root.path(), "a"), clone_in(root.path(), "b"));
        trust.grant(&a).unwrap();
        trust.grant(&b).unwrap();

        trust.revoke(&a).unwrap();

        let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
        let projects = &config(root.path())["projects"];
        assert!(projects.get(a).is_none(), "{projects}");
        assert_eq!(projects[b]["hasTrustDialogAccepted"], true);
        assert_eq!(dirs(&trust.recorded().unwrap()), [b]);
    }

    #[test]
    #[cfg(unix)]
    fn a_dir_reached_through_a_symlink_is_keyed_by_its_real_path_until_and_after_removal() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir_all(real.join("clone")).unwrap();
        std::os::unix::fs::symlink(&real, root.path().join("link")).unwrap();
        let via_link = root.path().join("link/clone");
        let trust = trust(root.path());

        trust.grant(&via_link).unwrap();
        let key = real.join("clone").canonicalize().unwrap();
        let key = key.to_str().unwrap();
        assert_eq!(
            config(root.path())["projects"][key]["hasTrustDialogAccepted"],
            true
        );

        std::fs::remove_dir(real.join("clone")).unwrap();
        trust.revoke(&via_link).unwrap();
        assert!(config(root.path())["projects"].get(key).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn a_symlinked_config_is_written_through_the_link() {
        let root = tempfile::tempdir().unwrap();
        let dotfiles = root.path().join("dotfiles");
        std::fs::create_dir(&dotfiles).unwrap();
        std::fs::write(dotfiles.join("claude.json"), "{}").unwrap();
        let link = Paths::under(root.path()).claude_json;
        std::os::unix::fs::symlink(dotfiles.join("claude.json"), &link).unwrap();

        trust(root.path()).grant(Path::new("/w/a")).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        let written = std::fs::read_to_string(dotfiles.join("claude.json")).unwrap();
        assert!(written.contains("/w/a"), "{written}");
    }

    fn clone_in(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn forgetting_gone_clones_removes_only_recorded_entries_whose_dir_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let trust = trust(root.path());
        let (gone, kept) = (clone_in(root.path(), "gone"), clone_in(root.path(), "kept"));
        let mine = root.path().join("mine");
        trust.grant(&gone).unwrap();
        trust.grant(&kept).unwrap();
        let mut file = config(root.path());
        file["projects"][mine.to_str().unwrap()] =
            serde_json::json!({"hasTrustDialogAccepted": true});
        write_json(&Paths::under(root.path()).claude_json, &file).unwrap();
        std::fs::remove_dir(&gone).unwrap();

        trust.forget_gone().unwrap();

        let projects = &config(root.path())["projects"];
        assert!(projects.get(gone.to_str().unwrap()).is_none(), "{projects}");
        assert_eq!(
            projects[kept.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(
            projects[mine.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(trust.recorded().unwrap().len(), 2);

        trust.forget_gone().unwrap();
        assert_eq!(dirs(&trust.recorded().unwrap()), [kept.to_str().unwrap()]);
    }

    #[test]
    fn forgetting_a_gone_clone_whose_entry_claude_already_dropped_drops_its_record_leaving_the_file()
     {
        let root = tempfile::tempdir().unwrap();
        let trust = trust(root.path());
        let gone = clone_in(root.path(), "gone");
        trust.grant(&gone).unwrap();
        std::fs::remove_dir(&gone).unwrap();
        let file = Paths::under(root.path()).claude_json;
        std::fs::write(&file, r#"{"projects": {}}"#).unwrap();

        trust.forget_gone().unwrap();

        assert!(trust.recorded().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            r#"{"projects": {}}"#
        );
    }

    #[test]
    fn an_entry_a_stale_save_puts_back_after_forgetting_is_removed_next_time() {
        let root = tempfile::tempdir().unwrap();
        let trust = trust(root.path());
        let gone = clone_in(root.path(), "gone");
        trust.grant(&gone).unwrap();
        let stale = std::fs::read_to_string(Paths::under(root.path()).claude_json).unwrap();
        std::fs::remove_dir(&gone).unwrap();

        trust.forget_gone().unwrap();
        std::fs::write(Paths::under(root.path()).claude_json, stale).unwrap();
        trust.forget_gone().unwrap();

        assert!(
            config(root.path())["projects"]
                .get(gone.to_str().unwrap())
                .is_none()
        );
        assert_eq!(dirs(&trust.recorded().unwrap()), [gone.to_str().unwrap()]);
    }

    /// A clone granted, removed and revoked, with what a Claude read of the
    /// file while the grant stood.
    fn revoked_gone_clone(root: &Path, trust: &Trust) -> (PathBuf, String) {
        let clone = clone_in(root, "clone");
        trust.grant(&clone).unwrap();
        let read_earlier = std::fs::read_to_string(&trust.config).unwrap();
        std::fs::remove_dir(&clone).unwrap();
        trust.revoke(&clone).unwrap();
        (clone, read_earlier)
    }

    fn lingering(root: &Path) -> Trust {
        Trust {
            linger: Duration::from_secs(600),
            ..trust(root)
        }
    }

    /// Changes the one recorded grant, as time passing would.
    fn restamp(trust: &Trust, change: impl FnOnce(&mut Grant)) {
        let mut recorded = trust.recorded().unwrap();
        let [Recorded::Grant(grant)] = recorded.as_mut_slice() else {
            panic!("{recorded:?}");
        };
        change(grant);
        trust.write_record(&recorded).unwrap();
    }

    #[test]
    fn an_entry_put_back_after_a_revoke_and_a_sweep_that_missed_it_is_still_removed() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, read_earlier) = revoked_gone_clone(root.path(), &trust);
        let key = clone.to_str().unwrap();
        assert!(config(root.path())["projects"].get(key).is_none());

        trust.forget_gone().unwrap();
        std::fs::write(&trust.config, read_earlier).unwrap();
        assert_eq!(trust.left_behind().unwrap().len(), 1);
        trust.forget_gone().unwrap();

        assert!(config(root.path())["projects"].get(key).is_none());
        assert!(trust.left_behind().unwrap().is_empty());
    }

    #[test]
    fn a_revoked_gone_clones_record_is_dropped_once_its_entry_has_stayed_gone() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, _) = revoked_gone_clone(root.path(), &trust);
        trust.forget_gone().unwrap();
        assert_eq!(dirs(&trust.recorded().unwrap()), [clone.to_str().unwrap()]);

        restamp(&trust, |grant| grant.removed_at = Some(epoch_secs() - 300));
        trust.forget_gone().unwrap();
        assert_eq!(trust.recorded().unwrap().len(), 1);
        restamp(&trust, |grant| grant.removed_at = Some(epoch_secs() - 600));
        trust.forget_gone().unwrap();
        assert!(trust.recorded().unwrap().is_empty());
    }

    #[test]
    fn a_dir_the_human_trusts_at_a_revoked_clones_path_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, theirs) = revoked_gone_clone(root.path(), &trust);

        std::fs::create_dir(&clone).unwrap();
        std::fs::write(&trust.config, &theirs).unwrap();
        trust.forget_gone().unwrap();
        assert!(trust.recorded().unwrap().is_empty());
        std::fs::remove_dir(&clone).unwrap();
        trust.forget_gone().unwrap();

        assert_eq!(std::fs::read_to_string(&trust.config).unwrap(), theirs);
    }

    #[test]
    fn a_grant_at_a_revoked_clones_path_stands_through_sweeps() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, _) = revoked_gone_clone(root.path(), &trust);
        let key = clone.to_str().unwrap();

        std::fs::create_dir(&clone).unwrap();
        trust.grant(&clone).unwrap();
        trust.forget_gone().unwrap();

        assert_eq!(
            config(root.path())["projects"][key]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(
            trust.recorded().unwrap(),
            [Recorded::Grant(Grant::standing(
                key.to_string(),
                trust.config.clone()
            ))]
        );
    }

    #[test]
    fn a_members_clone_away_for_one_feed_keeps_its_record_so_its_retire_removes_the_entry() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let clone = clone_in(root.path(), "clone");
        let key = clone.to_str().unwrap();
        trust.grant(&clone).unwrap();
        let held_by_its_claude = std::fs::read_to_string(&trust.config).unwrap();
        let aside = root.path().join("aside");
        std::fs::rename(&clone, &aside).unwrap();
        trust.forget_gone().unwrap();

        std::fs::rename(&aside, &clone).unwrap();
        std::fs::write(&trust.config, held_by_its_claude).unwrap();
        trust.forget_gone().unwrap();
        assert_eq!(dirs(&trust.recorded().unwrap()), [key]);
        assert_eq!(
            config(root.path())["projects"][key]["hasTrustDialogAccepted"],
            true
        );

        std::fs::remove_dir(&clone).unwrap();
        trust.revoke(&clone).unwrap();
        assert!(config(root.path())["projects"].get(key).is_none());
    }

    /// An entry for `clone` as Claude leaves it once a session that started
    /// `secs` from now has ended there.
    fn entry_of_a_session_started(trust: &Trust, clone: &Path, secs: i64) -> String {
        let started = (epoch_secs() as i64 + secs) * 1000;
        let projects = serde_json::json!({"projects": { clone.to_str().unwrap(): {
            "hasTrustDialogAccepted": true,
            "allowedTools": ["Bash(ls)"],
            "lastStartTime": started,
            "lastGracefulShutdown": true,
        }}})
        .to_string();
        std::fs::write(&trust.config, &projects).unwrap();
        projects
    }

    /// The entry a Claude of `clone` saves as it exits once its own was
    /// removed, which Claude Code 2.1.358 leaves unaccepted.
    fn late_save(trust: &Trust, clone: &Path) {
        entry_of_a_session_started(trust, clone, -60);
        change_entry(trust, clone, |entry| {
            entry["hasTrustDialogAccepted"] = Value::Bool(false);
            entry["allowedTools"] = serde_json::json!([]);
        });
    }

    fn change_entry(trust: &Trust, clone: &Path, change: impl FnOnce(&mut Value)) {
        let mut file = read_config(&trust.config).unwrap();
        change(&mut file["projects"][clone.to_str().unwrap()]);
        write_json(&trust.config, &file).unwrap();
    }

    #[test]
    fn an_entry_whose_session_started_after_the_revoke_is_the_humans_though_its_dir_is_gone() {
        for again in [Trust::forget_gone, |t: &Trust| {
            t.revoke(&t.record.with_file_name("clone"))
        }] {
            let root = tempfile::tempdir().unwrap();
            let trust = lingering(root.path());
            let (clone, _) = revoked_gone_clone(root.path(), &trust);
            let theirs = entry_of_a_session_started(&trust, &clone, 60);

            assert!(trust.left_behind().unwrap().is_empty());
            again(&trust).unwrap();

            assert_eq!(std::fs::read_to_string(&trust.config).unwrap(), theirs);
            assert!(trust.recorded().unwrap().is_empty());
        }
    }

    #[test]
    fn a_session_started_between_a_revoke_and_a_sweep_that_removed_a_late_save_is_the_humans() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, read_earlier) = revoked_gone_clone(root.path(), &trust);
        restamp(&trust, |grant| grant.revoked_at = Some(epoch_secs() - 300));
        std::fs::write(&trust.config, read_earlier).unwrap();
        trust.forget_gone().unwrap();

        let theirs = entry_of_a_session_started(&trust, &clone, -100);
        trust.forget_gone().unwrap();

        assert_eq!(std::fs::read_to_string(&trust.config).unwrap(), theirs);
    }

    #[test]
    fn an_entry_whose_session_started_before_the_revoke_is_a_late_save() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, _) = revoked_gone_clone(root.path(), &trust);
        late_save(&trust, &clone);

        assert_eq!(trust.left_behind().unwrap().len(), 1);
        trust.forget_gone().unwrap();

        assert_eq!(config(root.path())["projects"], serde_json::json!({}));
    }

    #[test]
    fn a_late_save_at_a_revoked_clones_remade_path_is_removed() {
        for again in [Trust::forget_gone, |t: &Trust| {
            t.revoke(&t.record.with_file_name("clone"))
        }] {
            let root = tempfile::tempdir().unwrap();
            let trust = lingering(root.path());
            let (clone, _) = revoked_gone_clone(root.path(), &trust);
            std::fs::create_dir_all(clone.join(".claude")).unwrap();
            again(&trust).unwrap();

            for _ in 0..2 {
                late_save(&trust, &clone);
                assert_eq!(trust.left_behind().unwrap().len(), 1);
                again(&trust).unwrap();
                assert_eq!(config(root.path())["projects"], serde_json::json!({}));
            }

            restamp(&trust, |grant| grant.removed_at = Some(epoch_secs() - 600));
            trust.forget_gone().unwrap();
            assert!(trust.recorded().unwrap().is_empty());
        }
    }

    /// Each `again` leaves the entry `change` makes of a late save at a
    /// revoked clone's remade path, and drops the record.
    fn assert_left_alone_at_a_remade_path(change: fn(&mut Value)) {
        for again in [Trust::forget_gone, |t: &Trust| {
            t.revoke(&t.record.with_file_name("clone"))
        }] {
            let root = tempfile::tempdir().unwrap();
            let trust = lingering(root.path());
            let (clone, _) = revoked_gone_clone(root.path(), &trust);
            std::fs::create_dir(&clone).unwrap();
            late_save(&trust, &clone);
            change_entry(&trust, &clone, change);
            let theirs = config(root.path());

            assert!(trust.left_behind().unwrap().is_empty());
            again(&trust).unwrap();

            assert_eq!(config(root.path()), theirs);
            assert!(trust.recorded().unwrap().is_empty());
        }
    }

    /// As a session resumed there, or the retired Claude's exit save merged
    /// into the human's entry, may leave it.
    #[test]
    fn an_accepted_entry_at_a_remade_path_is_left_alone_though_it_looks_like_a_late_save() {
        assert_left_alone_at_a_remade_path(|entry| {
            entry["hasTrustDialogAccepted"] = Value::Bool(true);
            entry["allowedTools"] = serde_json::json!(["Bash(ls)"]);
        });
    }

    #[test]
    fn an_entry_at_a_remade_path_whose_session_still_runs_is_left_alone() {
        assert_left_alone_at_a_remade_path(|entry| {
            entry["lastGracefulShutdown"] = Value::Bool(false);
        });
    }

    #[test]
    fn removing_an_entry_again_remembers_it_for_as_long_again() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (_, read_earlier) = revoked_gone_clone(root.path(), &trust);
        restamp(&trust, |grant| grant.removed_at = Some(epoch_secs() - 700));
        std::fs::write(&trust.config, &read_earlier).unwrap();
        trust.forget_gone().unwrap();
        trust.forget_gone().unwrap();

        std::fs::write(&trust.config, &read_earlier).unwrap();
        trust.forget_gone().unwrap();

        assert_eq!(config(root.path())["projects"], serde_json::json!({}));
    }

    #[test]
    fn a_removal_stamped_in_the_future_doesnt_keep_the_record() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        revoked_gone_clone(root.path(), &trust);
        restamp(&trust, |grant| {
            grant.removed_at = Some(epoch_secs() + 86_400)
        });

        trust.forget_gone().unwrap();

        assert!(trust.recorded().unwrap().is_empty());
    }

    /// A symlink to itself can't be followed, so whether it exists can't be told.
    #[cfg(unix)]
    #[test]
    fn a_revoked_clones_record_is_kept_while_its_path_cant_be_read() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, read_earlier) = revoked_gone_clone(root.path(), &trust);
        restamp(&trust, |grant| grant.removed_at = Some(epoch_secs() - 700));
        std::os::unix::fs::symlink(&clone, &clone).unwrap();
        assert!(clone.try_exists().is_err());
        std::fs::write(&trust.config, &read_earlier).unwrap();
        let recorded = trust.recorded().unwrap();

        trust.forget_gone().unwrap();
        assert_eq!(trust.recorded().unwrap(), recorded);

        std::fs::remove_file(&clone).unwrap();
        trust.forget_gone().unwrap();
        assert_eq!(config(root.path())["projects"], serde_json::json!({}));
    }

    #[test]
    fn a_revoked_clones_record_is_kept_while_its_claude_json_cant_be_read() {
        for remade in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let trust = lingering(root.path());
            let (clone, _) = revoked_gone_clone(root.path(), &trust);
            restamp(&trust, |grant| grant.removed_at = Some(epoch_secs() - 700));
            if remade {
                std::fs::create_dir(&clone).unwrap();
            }
            std::fs::write(&trust.config, "not json").unwrap();
            let recorded = trust.recorded().unwrap();

            trust.forget_gone().unwrap_err();
            assert_eq!(trust.recorded().unwrap(), recorded);

            late_save(&trust, &clone);
            trust.forget_gone().unwrap();
            assert_eq!(config(root.path())["projects"], serde_json::json!({}));
        }
    }

    #[test]
    fn revoking_again_keeps_when_the_grant_first_ended() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, _) = revoked_gone_clone(root.path(), &trust);
        restamp(&trust, |grant| grant.revoked_at = Some(epoch_secs() - 300));
        trust.revoke(&clone).unwrap();

        let theirs = entry_of_a_session_started(&trust, &clone, -100);
        trust.forget_gone().unwrap();

        assert_eq!(std::fs::read_to_string(&trust.config).unwrap(), theirs);
    }

    #[test]
    fn revoking_again_leaves_a_dir_the_human_trusts_at_the_path() {
        let root = tempfile::tempdir().unwrap();
        let trust = lingering(root.path());
        let (clone, theirs) = revoked_gone_clone(root.path(), &trust);
        std::fs::create_dir(&clone).unwrap();
        std::fs::write(&trust.config, &theirs).unwrap();

        trust.revoke(&clone).unwrap();

        assert_eq!(std::fs::read_to_string(&trust.config).unwrap(), theirs);
        assert!(trust.recorded().unwrap().is_empty());
    }

    /// A [`Trust`] recording in `root`, granting in `config_dir`'s
    /// `.claude.json` as `CLAUDE_CONFIG_DIR` would, else in `root`'s.
    fn trust_with_config_dir(root: &Path, config_dir: Option<&Path>) -> Trust {
        Trust {
            config: config_dir.unwrap_or(root).join(".claude.json"),
            config_dir: config_dir.map(Path::to_path_buf),
            record: root.join("trusted.json"),
            home: None,
            settle: Duration::ZERO,
            linger: Duration::ZERO,
            keys: Keys::HOST,
        }
    }

    #[test]
    fn a_sweep_under_another_claude_config_dir_removes_the_entry_from_the_file_granted_into() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let granting = trust_with_config_dir(root.path(), Some(&config_dir));
        let sweeping = trust_with_config_dir(root.path(), None);
        let gone = clone_in(root.path(), "gone");
        granting.grant(&gone).unwrap();
        std::fs::remove_dir(&gone).unwrap();

        sweeping.forget_gone().unwrap();

        let granted = read_json(&config_dir.join(".claude.json"))
            .unwrap()
            .unwrap();
        assert!(
            granted["projects"].get(gone.to_str().unwrap()).is_none(),
            "{granted}"
        );
        assert!(!root.path().join(".claude.json").exists());
        assert_eq!(sweeping.recorded().unwrap().len(), 1);

        sweeping.forget_gone().unwrap();
        assert!(sweeping.recorded().unwrap().is_empty());
    }

    #[test]
    fn revoking_under_another_claude_config_dir_removes_the_entry_from_the_file_granted_into() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let granting = trust_with_config_dir(root.path(), Some(&config_dir));
        let revoking = trust_with_config_dir(root.path(), None);
        let clone = clone_in(root.path(), "clone");
        granting.grant(&clone).unwrap();

        revoking.revoke(&clone).unwrap();

        let granted = read_json(&config_dir.join(".claude.json"))
            .unwrap()
            .unwrap();
        assert!(
            granted["projects"].get(clone.to_str().unwrap()).is_none(),
            "{granted}"
        );
        assert!(revoking.recorded().unwrap().is_empty());
    }

    #[test]
    fn left_behind_under_another_claude_config_dir_names_the_file_granted_into() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let granting = trust_with_config_dir(root.path(), Some(&config_dir));
        let gone = clone_in(root.path(), "gone");
        granting.grant(&gone).unwrap();
        std::fs::remove_dir(&gone).unwrap();

        let left = trust_with_config_dir(root.path(), None)
            .left_behind()
            .unwrap();

        assert_eq!(
            left,
            [Grant::standing(
                gone.to_str().unwrap().to_string(),
                config_dir.join(".claude.json")
            )]
        );
    }

    /// A record from before grants named their file: `dirs` bare, with
    /// their entries in `config_dir`'s `.claude.json`.
    fn unnamed_records(root: &Path, config_dir: &Path, dirs: &[&str]) {
        std::fs::write(
            root.join("trusted.json"),
            serde_json::json!(dirs).to_string(),
        )
        .unwrap();
        let projects: Map<String, Value> = (dirs.iter())
            .map(|dir| {
                (
                    dir.to_string(),
                    serde_json::json!({"hasTrustDialogAccepted": true}),
                )
            })
            .collect();
        let entries = serde_json::json!({ "projects": projects });
        write_json(&config_dir.join(".claude.json"), &entries).unwrap();
    }

    #[test]
    fn a_record_naming_no_file_survives_a_sweep_under_another_config_dir_and_doctor_names_it() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let gone = clone_in(root.path(), "gone");
        let gone = gone.to_str().unwrap();
        unnamed_records(root.path(), &config_dir, &[gone]);
        std::fs::remove_dir(gone).unwrap();
        let granted = std::fs::read_to_string(config_dir.join(".claude.json")).unwrap();
        let sweeping = trust_with_config_dir(root.path(), None);

        sweeping.forget_gone().unwrap();

        assert_eq!(dirs(&sweeping.recorded().unwrap()), [gone]);
        let after = std::fs::read_to_string(config_dir.join(".claude.json")).unwrap();
        assert_eq!(after, granted);
        let left = trust_with_config_dir(root.path(), Some(&config_dir))
            .left_behind()
            .unwrap();
        assert_eq!(
            left,
            [Grant::standing(
                gone.to_string(),
                config_dir.join(".claude.json")
            )]
        );
    }

    #[test]
    fn a_sweep_removing_an_unnamed_records_entry_names_its_file_so_a_later_miss_drops_it() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let gone = clone_in(root.path(), "gone");
        let gone = gone.to_str().unwrap();
        unnamed_records(root.path(), &config_dir, &[gone]);
        std::fs::remove_dir(gone).unwrap();
        let under_config_dir = trust_with_config_dir(root.path(), Some(&config_dir));

        under_config_dir.forget_gone().unwrap();

        let granted = read_json(&config_dir.join(".claude.json"))
            .unwrap()
            .unwrap();
        assert!(granted["projects"].get(gone).is_none(), "{granted}");
        let recorded = under_config_dir.recorded().unwrap();
        assert!(
            matches!(&recorded[..], [Recorded::Grant(g)] if g.dir == gone && g.config == config_dir.join(".claude.json")),
            "{recorded:?}"
        );

        trust_with_config_dir(root.path(), None)
            .forget_gone()
            .unwrap();
        assert!(under_config_dir.recorded().unwrap().is_empty());
    }

    #[test]
    fn revoking_a_record_naming_no_file_under_another_config_dir_keeps_it_for_its_own() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let clone = clone_in(root.path(), "clone");
        let clone = clone.to_str().unwrap();
        unnamed_records(root.path(), &config_dir, &[clone]);
        let under_config_dir = trust_with_config_dir(root.path(), Some(&config_dir));

        trust_with_config_dir(root.path(), None)
            .revoke(Path::new(clone))
            .unwrap();
        assert_eq!(dirs(&under_config_dir.recorded().unwrap()), [clone]);

        under_config_dir.revoke(Path::new(clone)).unwrap();
        let granted = read_json(&config_dir.join(".claude.json"))
            .unwrap()
            .unwrap();
        assert!(granted["projects"].get(clone).is_none(), "{granted}");
        assert!(under_config_dir.recorded().unwrap().is_empty());
    }

    #[test]
    fn a_record_naming_no_file_survives_a_running_file_that_lacks_its_entry() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let gone = clone_in(root.path(), "gone");
        let gone = gone.to_str().unwrap();
        unnamed_records(root.path(), &config_dir, &[gone]);
        std::fs::remove_dir(gone).unwrap();
        let running = root.path().join(".claude.json");
        std::fs::write(&running, r#"{"projects": {"/mine": {}}}"#).unwrap();
        let under_home = trust_with_config_dir(root.path(), None);

        under_home.forget_gone().unwrap();
        under_home.revoke(Path::new(gone)).unwrap();

        assert_eq!(
            under_home.recorded().unwrap(),
            [Recorded::Dir(gone.to_string())]
        );
        assert_eq!(
            std::fs::read_to_string(&running).unwrap(),
            r#"{"projects": {"/mine": {}}}"#
        );
    }

    /// A clone path recorded with no file, its entry in `config_dir`'s
    /// `.claude.json`, then reused by a grant in `root`'s.
    fn reused_unnamed_path(root: &Path, config_dir: &Path) -> PathBuf {
        let clone = clone_in(root, "clone");
        unnamed_records(root, config_dir, &[clone.to_str().unwrap()]);
        trust_with_config_dir(root, None).grant(&clone).unwrap();
        clone
    }

    fn assert_a_later_sweep_removes_the_old_entry(root: &Path, config_dir: &Path, clone: &str) {
        let recorded = trust_with_config_dir(root, None).recorded().unwrap();
        assert!(
            recorded.contains(&Recorded::Dir(clone.to_string())),
            "{recorded:?}"
        );
        trust_with_config_dir(root, Some(config_dir))
            .forget_gone()
            .unwrap();
        let old = read_json(&config_dir.join(".claude.json"))
            .unwrap()
            .unwrap();
        assert!(old["projects"].get(clone).is_none(), "{old}");
    }

    #[test]
    fn a_sweep_removing_a_reused_paths_newer_grant_keeps_its_record_naming_no_file() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let clone = reused_unnamed_path(root.path(), &config_dir);
        std::fs::remove_dir(&clone).unwrap();
        let sweeping = trust_with_config_dir(root.path(), None);

        // The first removes the newer grant's entry, the second drops its record.
        sweeping.forget_gone().unwrap();
        sweeping.forget_gone().unwrap();

        let clone = clone.to_str().unwrap();
        assert_eq!(dirs(&sweeping.recorded().unwrap()), [clone]);
        assert_a_later_sweep_removes_the_old_entry(root.path(), &config_dir, clone);
    }

    #[test]
    fn revoking_a_reused_paths_newer_grant_keeps_its_record_naming_no_file() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let clone = reused_unnamed_path(root.path(), &config_dir);
        let revoking = trust_with_config_dir(root.path(), None);

        revoking.revoke(&clone).unwrap();

        let running = read_json(&root.path().join(".claude.json"))
            .unwrap()
            .unwrap();
        let key = clone.to_str().unwrap();
        assert!(running["projects"].get(key).is_none(), "{running}");
        std::fs::remove_dir(&clone).unwrap();
        assert_a_later_sweep_removes_the_old_entry(root.path(), &config_dir, key);
    }

    #[test]
    fn regranting_an_unnamed_records_path_in_its_own_file_leaves_no_record_once_revoked() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone_in(root.path(), "clone");
        let key = clone.to_str().unwrap();
        unnamed_records(root.path(), root.path(), &[key]);
        let trust = trust_with_config_dir(root.path(), None);

        trust.grant(&clone).unwrap();
        assert_eq!(
            trust.recorded().unwrap(),
            [Recorded::Grant(Grant::standing(
                key.to_string(),
                root.path().join(".claude.json")
            ))]
        );
        trust.revoke(&clone).unwrap();
        assert!(trust.recorded().unwrap().is_empty());

        // The human trusts a dir of their own there, later gone.
        let theirs =
            serde_json::json!({"projects": { key: {"hasTrustDialogAccepted": true} }}).to_string();
        let file = root.path().join(".claude.json");
        std::fs::write(&file, &theirs).unwrap();
        std::fs::remove_dir(&clone).unwrap();
        trust.forget_gone().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
    }

    #[test]
    fn a_grant_over_an_entry_that_isnt_accepted_keeps_the_record_naming_no_file() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let clone = clone_in(root.path(), "clone");
        let key = clone.to_str().unwrap();
        unnamed_records(root.path(), &config_dir, &[key]);
        // As Claude writes for a dir it ran in without its trust being asked.
        let untrusted =
            serde_json::json!({"projects": { key: {"hasTrustDialogAccepted": false} }}).to_string();
        std::fs::write(root.path().join(".claude.json"), untrusted).unwrap();
        let granting = trust_with_config_dir(root.path(), None);

        granting.grant(&clone).unwrap();

        assert_eq!(dirs(&granting.recorded().unwrap()), [key, key]);
        std::fs::remove_dir(&clone).unwrap();
        assert_a_later_sweep_removes_the_old_entry(root.path(), &config_dir, key);
    }

    #[test]
    fn a_sweep_that_changes_no_record_leaves_the_record_file_unwritten() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        unnamed_records(
            root.path(),
            &clone_in(root.path(), "claude-config"),
            &[gone.to_str().unwrap()],
        );
        let record = root.path().join("trusted.json");
        // A write renames a new file over it.
        let written = || std::fs::metadata(&record).unwrap().ino();
        let before = written();

        trust_with_config_dir(root.path(), None)
            .forget_gone()
            .unwrap();

        assert_eq!(written(), before);
    }

    #[test]
    fn granting_a_dir_recorded_without_a_file_records_the_file_it_went_into() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let clone = clone_in(root.path(), "clone");
        unnamed_records(root.path(), root.path(), &[clone.to_str().unwrap()]);
        let granting = trust_with_config_dir(root.path(), Some(&config_dir));

        granting.grant(&clone).unwrap();

        let named = Recorded::Grant(Grant::standing(
            clone.to_str().unwrap().to_string(),
            config_dir.join(".claude.json"),
        ));
        assert!(granting.recorded().unwrap().contains(&named));
    }

    #[test]
    fn a_sweep_of_a_grant_whose_config_dir_is_gone_drops_its_record_and_makes_no_dir() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let gone = clone_in(root.path(), "gone");
        trust_with_config_dir(root.path(), Some(&config_dir))
            .grant(&gone)
            .unwrap();
        std::fs::remove_dir(&gone).unwrap();
        std::fs::remove_dir_all(&config_dir).unwrap();
        let sweeping = trust_with_config_dir(root.path(), None);

        sweeping.forget_gone().unwrap();

        assert!(sweeping.recorded().unwrap().is_empty());
        assert!(!config_dir.exists());
    }

    #[test]
    fn a_dir_granted_in_two_config_files_is_recorded_for_each() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = clone_in(root.path(), "claude-config");
        let clone = clone_in(root.path(), "clone");
        trust_with_config_dir(root.path(), Some(&config_dir))
            .grant(&clone)
            .unwrap();
        let home = trust_with_config_dir(root.path(), None);
        home.grant(&clone).unwrap();

        home.revoke(&clone).unwrap();

        for file in [
            config_dir.join(".claude.json"),
            root.path().join(".claude.json"),
        ] {
            let config = read_json(&file).unwrap().unwrap();
            assert!(
                config["projects"].get(clone.to_str().unwrap()).is_none(),
                "{}: {config}",
                file.display()
            );
        }
        assert!(home.recorded().unwrap().is_empty());
    }

    #[test]
    fn forgetting_with_nothing_recorded_writes_nothing() {
        let root = tempfile::tempdir().unwrap();

        trust(root.path()).forget_gone().unwrap();

        assert!(!Paths::under(root.path()).claude_json.exists());
        assert!(!root.path().join("trusted.json").exists());
    }

    #[test]
    fn left_behind_names_gone_recorded_clones_whose_entry_remains_and_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let trust = trust(root.path());
        let (gone, dropped, kept) = (
            clone_in(root.path(), "gone"),
            clone_in(root.path(), "dropped"),
            clone_in(root.path(), "kept"),
        );
        for dir in [&gone, &dropped, &kept] {
            trust.grant(dir).unwrap();
        }
        let mut file = config(root.path());
        let projects = file["projects"].as_object_mut().unwrap();
        projects.remove(dropped.to_str().unwrap());
        write_json(&Paths::under(root.path()).claude_json, &file).unwrap();
        std::fs::remove_dir(&gone).unwrap();
        std::fs::remove_dir(&dropped).unwrap();
        let before = std::fs::read_to_string(Paths::under(root.path()).claude_json).unwrap();

        let left = trust.left_behind().unwrap();

        let left: Vec<&str> = left.iter().map(|g| g.dir.as_str()).collect();
        assert_eq!(left, [gone.to_str().unwrap()]);
        let after = std::fs::read_to_string(Paths::under(root.path()).claude_json).unwrap();
        assert_eq!(after, before);
        assert_eq!(trust.recorded().unwrap().len(), 3);
    }

    #[test]
    fn the_trust_dialog_is_recognized_by_its_own_options_in_each_wording() {
        let rule = "\u{2500}".repeat(40);
        let box_rule = "\u{2500}".repeat(44);
        let learn = " Files here can run code without asking. Learn more: \
                     https://code.claude.com/docs/en/permissions";
        for screen in [
            format!(
                "$ claude\n\n{rule}\n Trust this folder?\n\n /w/a\n\n{learn}\n\n \
                 \u{276f} No, exit\n   Yes, I trust this folder\n\n enter to confirm \u{b7} esc to cancel\n"
            ),
            format!(
                "$ claude\n\n{rule}\n Trust this repository?\n\n /w/main\n Opened from /w/worktrees/a\n\n\
                 {learn}\n\n \u{276f} No, exit\n   Yes, I trust this repository\n\n \
                 enter to confirm \u{b7} esc to cancel\n"
            ),
            format!(
                "{rule}\n Trust every worktree listed in this folder, now or later?\n\n /w\n\n \
                 \u{276f} No, exit\n   Yes, trust every listed worktree\n"
            ),
            format!(
                "{rule}\n Trust this repository?\n\n /w/main\n\n \u{276f} No, continue without \
                 trusting the repository\n   Yes, I trust this repository\n"
            ),
            format!(
                "{rule}\n Accessing workspace:\n\n /w/a\n\n \u{276f} No, exit\n   \
                 Yes, I trust this folder\n\n enter to confirm\n"
            ),
            format!(
                "\u{256d}{box_rule}\u{256e}\n\u{2502} Do you trust the files in this folder? \u{2502}\n\
                 \u{2502} /w/a \u{2502}\n\u{2502} \u{276f} 1. Yes, proceed \u{2502}\n\
                 \u{2502}   2. No, exit \u{2502}\n\u{2570}{box_rule}\u{256f}\n"
            ),
        ] {
            assert!(dialog_showing(&screen), "{screen}");
        }
    }

    #[test]
    fn the_trust_dialog_is_recognized_wrapped_in_a_narrow_pane() {
        let rule = "\u{2500}".repeat(21);
        for (yes, folder) in [
            ("Yes, I trust this", "folder"),
            ("Yes, I trust", "this folder"),
        ] {
            let screen = format!(
                "{rule}\n Trust this folder?\n\n \u{2502} /w/a\n\n Files here can run\n code without\n \
                 asking.\n Learn more\n\n \u{276f} No, exit\n   {yes}\n   {folder}\n\n \
                 enter to confirm \u{b7}\n esc to cancel\n"
            );
            assert!(dialog_showing(&screen), "{screen}");
        }
    }

    #[test]
    fn the_trust_dialog_is_recognized_in_a_pane_too_short_for_its_options() {
        let footer = " enter to confirm \u{b7} esc to cancel\n Trusting: /w/a\n";
        for screen in [
            format!(" \u{276f} No, exit\n{footer}"),
            format!(" \u{276f} Yes, I trust this folder\n{footer}"),
            " Trusting: /w/a\n".to_string(),
            " Trusting: /w/proj/work\n trees/a\n\n".to_string(),
            footer.to_string(),
            " enter to confirm \u{b7} esc\n to cancel\n Trusting: /\u{2026}ars] \u{2026}proj\n\n"
                .to_string(),
            " to cancel\n Trusting: /\u{2026}ars] \u{2026}proj\n\n".to_string(),
            " enter to confirm\n Trusting: /w/a\n".to_string(),
            " \u{276f} No, exit\n enter to confirm\n Trusting: /w/proj/work\n trees/a\n"
                .to_string(),
            " To trust this folder, first make the window taller\n".to_string(),
        ] {
            assert!(dialog_showing(&screen), "{screen}");
        }
    }

    #[test]
    fn a_permission_prompt_quoting_the_dialog_is_not_the_dialog() {
        let rule = "\u{2500}".repeat(40);
        for screen in [
            String::new(),
            format!(
                "{rule}\n Bash command\n  rg -n 'trust this folder?' src\n Do you want to proceed?\n\
                 \u{276f} 1. Yes\n  2. No\n"
            ),
            format!(
                "\u{23fa} The dialog asks \"Do you trust this folder?\"\n{rule}\n Bash command\n  ls\n\
                 \u{276f} 1. Yes\n  2. No\n"
            ),
            format!(
                "{rule}\n Edit file src/status.rs\n  12 + \"\u{276f} No, exit\\n   Yes, I trust this folder\\n\",\n\
                 Do you want to make this edit?\n\u{276f} 1. Yes\n  2. No\n"
            ),
            format!(
                " \u{276f} No, exit\n   Yes, I trust this folder\n{rule}\n \u{276f} 1. Yes\n  2. No\n"
            ),
            format!(" Trusting: /w/a\n{rule}\n \u{276f} 1. Yes\n  2. No\n"),
            " some output\n Trusting: the cache to warm\n now running\n".to_string(),
            format!("{rule}\n Trusting: the cache to warm\n"),
            " press enter to confirm\n Trusting: the cache to warm\n".to_string(),
            " enter to confirm the run\n Trusting: the cache to warm\n".to_string(),
            " enter to confirm\n some output\n Trusting: the cache to warm\n".to_string(),
            format!(
                "{rule}\n Failing tests\n \u{276f} 1. Yes, proceed\n   \
                 2. No, continue without tests\n"
            ),
            format!(
                "{rule}\n Managed settings require approval\n \u{276f} 1. Yes, I trust these settings\n  \
                 2. No, exit Claude Code\n"
            ),
            format!("{rule}\n \u{276f} 1. No, exit\n  2. Yes, I accept\n"),
            format!(
                "{rule}\n Ship it?\n \u{276f} 1. Yes, proceed\n   2. No, cancel\n   3. Type something.\n"
            ),
            format!("{rule}\n \u{276f} 1. Yes, proceed with the release\n   2. No, wait\n"),
            format!(
                "{rule}\n Bash command\n  cat <<'EOF'\n  Yes, proceed\n  EOF\n Do you want to proceed?\n\
                 \u{276f} 1. Yes\n  2. Yes, and don't ask again\n  \
                 3. No, and tell Claude what to do differently (esc)\n"
            ),
            format!("{rule}\n \u{276f} 1. Yes,\n    proceed\n   2. No, thanks\n"),
            format!(
                "{rule}\n \u{276f} 1. Yes, I trust this folder\n   2. No, and tell Claude what to do \
                 differently (esc)\n"
            ),
        ] {
            assert!(!dialog_showing(&screen), "{screen}");
        }
    }

    #[test]
    fn revoking_leaves_an_entry_loopherd_never_granted() {
        let root = tempfile::tempdir().unwrap();
        let file = Paths::under(root.path()).claude_json;
        let humans = r#"{"projects": {"/w/mine": {"hasTrustDialogAccepted": true}}}"#;
        std::fs::write(&file, humans).unwrap();

        trust(root.path()).revoke(Path::new("/w/mine")).unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), humans);
    }
}

#[cfg(test)]
mod windows_keys {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_grant_waits_out_a_brief_reader_of_claudes_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("clone");
        std::fs::create_dir(&dir).unwrap();
        let file = root.path().join("claude.json");
        std::fs::write(&file, "{}").unwrap();
        let trust = Trust::under(root.path());

        replace::while_briefly_read(&file, || trust.grant(&dir)).unwrap();

        assert_eq!(trust.trusts(&dir).unwrap(), Trusted::Yes);
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_dir_is_trusted_under_the_key_claude_writes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("clone");
        std::fs::create_dir(&dir).unwrap();
        let trust = Trust::under(root.path());
        trust.grant(&dir).unwrap();
        let file = root.path().join("claude.json");
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let keys: Vec<String> = config["projects"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys.len(), 1, "{keys:?}");
        assert!(keys[0].ends_with("/clone"), "{keys:?}");
        assert!(
            !keys[0].starts_with("//?/") && !keys[0].contains('\\'),
            "{keys:?}"
        );

        let backslashed = keys[0].replace('/', "\\");
        let claudes =
            serde_json::json!({"projects": {&backslashed: {"hasTrustDialogAccepted": true}}});
        std::fs::write(&file, claudes.to_string()).unwrap();
        assert_eq!(
            trust.trusts(&dir).unwrap(),
            Trusted::Misspelled(Misspelling {
                held: backslashed,
                key: keys[0].clone(),
            })
        );
    }

    fn windows_trust(root: &Path) -> Trust {
        Trust::under(root).with_windows_keys()
    }

    /// A dir under `root`, and the exact key Claude reads for it.
    fn windows_clone(root: &Path) -> (PathBuf, String) {
        let dir = root.join("clone");
        std::fs::create_dir(&dir).unwrap();
        let key = key(&dir, Keys::Windows).unwrap();
        (dir, key)
    }

    fn projects(root: &Path) -> Value {
        let text = std::fs::read_to_string(root.join("claude.json")).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["projects"].clone()
    }

    fn write_projects(root: &Path, projects: Value) {
        let config = serde_json::json!({ "projects": projects });
        std::fs::write(root.join("claude.json"), config.to_string()).unwrap();
    }

    #[test]
    fn a_windows_grant_writes_the_exact_key_over_another_spelling() {
        let root = tempfile::tempdir().unwrap();
        let (dir, key) = windows_clone(root.path());
        let backslashed = key.replace('/', "\\");
        write_projects(
            root.path(),
            serde_json::json!({ &backslashed: {"hasTrustDialogAccepted": false} }),
        );

        windows_trust(root.path()).grant(&dir).unwrap();

        assert_eq!(projects(root.path())[&key]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn a_windows_revoke_removes_every_spelling() {
        let root = tempfile::tempdir().unwrap();
        let (dir, key) = windows_clone(root.path());
        let trust = windows_trust(root.path());
        trust.grant(&dir).unwrap();
        let backslashed = key.replace('/', "\\");
        write_projects(
            root.path(),
            serde_json::json!({
                &key: {"hasTrustDialogAccepted": true},
                &backslashed: {"hasTrustDialogAccepted": true},
            }),
        );

        trust.revoke(&dir).unwrap();

        assert_eq!(projects(root.path()), serde_json::json!({}));
        assert!(trust.recorded().unwrap().is_empty());
    }

    #[test]
    fn a_windows_sweep_of_a_gone_clone_removes_every_spelling() {
        let root = tempfile::tempdir().unwrap();
        let (dir, key) = windows_clone(root.path());
        let trust = windows_trust(root.path());
        trust.grant(&dir).unwrap();
        let backslashed = key.replace('/', "\\");
        write_projects(
            root.path(),
            serde_json::json!({
                &key: {"hasTrustDialogAccepted": true},
                &backslashed: {"hasTrustDialogAccepted": true},
            }),
        );
        std::fs::remove_dir(&dir).unwrap();

        trust.forget_gone().unwrap();

        assert_eq!(projects(root.path()), serde_json::json!({}));
    }

    #[test]
    fn a_windows_lookup_takes_only_the_exact_key_and_names_another_spelling() {
        let accepted =
            |key: &str| serde_json::json!({"projects": { key: {"hasTrustDialogAccepted": true} }});
        let windows = |config: &Value| lookup(config, "C:/Users/me/repo", None, Keys::Windows);

        assert_eq!(windows(&accepted("C:/Users/me/repo")), Trusted::Yes);
        assert_eq!(windows(&accepted("C:/Users/me")), Trusted::Yes);
        for other in [
            r"C:\Users\me\repo",
            "c:/Users/me/repo",
            r"c:\Users\me",
            "C:/users/me/repo",
            r"c:\USERS\Me",
        ] {
            assert_eq!(
                windows(&accepted(other)),
                Trusted::Misspelled(Misspelling {
                    held: other.to_string(),
                    key: "C:/Users/me/repo".to_string(),
                }),
                "{other}"
            );
        }
        assert_eq!(windows(&accepted("D:/Users/me/repo")), Trusted::No);
        assert_eq!(
            lookup(
                &accepted("c:/Users/me"),
                "C:/Users/me/repo",
                Some("C:/Users/me"),
                Keys::Windows
            ),
            Trusted::No
        );
    }

    #[test]
    fn a_windows_home_trusted_in_another_case_isnt_named_for_a_dir_below_it() {
        let config =
            serde_json::json!({"projects": {"C:/users/ME": {"hasTrustDialogAccepted": true}}});
        assert_eq!(
            lookup(
                &config,
                "C:/Users/me/repo",
                Some("C:/Users/me"),
                Keys::Windows
            ),
            Trusted::No
        );
    }

    #[test]
    fn a_posix_lookup_names_no_other_case() {
        let config = serde_json::json!({"projects": {"/w/Repo": {"hasTrustDialogAccepted": true}}});
        assert_eq!(lookup(&config, "/w/repo", None, Keys::Posix), Trusted::No);
    }

    #[test]
    fn a_windows_revoke_and_sweep_keep_an_entry_differing_in_the_rest_of_the_paths_case() {
        let root = tempfile::tempdir().unwrap();
        let (dir, key) = windows_clone(root.path());
        let trust = windows_trust(root.path());
        let humans = key.replace("/clone", "/CLONE");
        let both = serde_json::json!({
            &key: {"hasTrustDialogAccepted": true},
            &humans: {"hasTrustDialogAccepted": true},
        });
        let kept = serde_json::json!({ &humans: {"hasTrustDialogAccepted": true} });

        trust.grant(&dir).unwrap();
        write_projects(root.path(), both.clone());
        trust.revoke(&dir).unwrap();
        assert_eq!(projects(root.path()), kept);

        trust.grant(&dir).unwrap();
        write_projects(root.path(), both);
        std::fs::remove_dir(&dir).unwrap();
        trust.forget_gone().unwrap();
        assert_eq!(projects(root.path()), kept);
    }

    #[test]
    fn a_canonical_windows_path_is_keyed_as_claude_writes_it() {
        assert_eq!(windows_key(r"\\?\C:\Users\me\repo"), "C:/Users/me/repo");
        assert_eq!(
            windows_key(r"\\?\UNC\server\share\repo"),
            "//server/share/repo"
        );
        assert_eq!(windows_key(r"C:\Users\me\repo"), "C:/Users/me/repo");
    }

    #[test]
    fn either_slash_and_drive_letter_case_name_the_same_windows_dir() {
        let ours = windows_comparable(r"\\?\C:\Users\me\repo");
        for claudes in [r"C:\Users\me\repo", "C:/Users/me/repo", "c:/Users/me/repo"] {
            assert_eq!(windows_comparable(claudes), ours, "{claudes}");
        }
        assert_ne!(windows_comparable("D:/Users/me/repo"), ours);
    }
}
