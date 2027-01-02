//! Git LFS locks a card names, taken together before its member starts,
//! recorded in one ledger per repo and git user, and released by recorded
//! id once the member leaves (D299, D315).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ledger::{AgentRecord, Ledger};
use crate::report::{Body, Entry, Mailboxes};

/// How long one taker waits for another's turn at a ledger.
const LEDGER_WAIT: Duration = Duration::from_secs(60);

const LINE: &str = "locks:";

/// A line that starts like a `locks:` line but isn't `locks: <entry>[, <entry>…]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed {
    pub line: String,
}

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let line = crate::private_names::quoted(&self.line);
        write!(f, "malformed locks line: {line}")
    }
}

impl std::error::Error for Malformed {}

/// The paths and globs `card`'s `locks:` lines name, in their order; empty
/// when it has none. Spelled like `blocked-by:`: lowercase at the very start
/// of a line, then comma-separated entries, each relative to the repo root.
pub fn wanted(card: &str) -> Result<Vec<String>, Malformed> {
    let mut entries = vec![];
    for line in card.lines().map(|l| l.trim_end_matches('\r')) {
        if !names_locks(line) {
            continue;
        }
        let malformed = || Malformed {
            line: line.to_string(),
        };
        let listed = line.strip_prefix(LINE).ok_or_else(malformed)?;
        for entry in listed.split(',').map(str::trim) {
            if !is_repo_path(entry) {
                return Err(malformed());
            }
            entries.push(entry.to_string());
        }
    }
    Ok(entries)
}

/// Whether `line` reads as a `locks:` line, well spelled or not.
fn names_locks(line: &str) -> bool {
    line.trim_start().to_ascii_lowercase().starts_with(LINE)
}

fn is_repo_path(entry: &str) -> bool {
    !entry.is_empty()
        && !entry.contains('\\')
        && entry
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A card's `locks:` entry naming no path `.gitattributes` marks `lockable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unlockable {
    pub entry: String,
}

impl std::fmt::Display for Unlockable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{} names no path .gitattributes marks lockable",
            crate::private_names::quoted(&self.entry)
        )
    }
}

impl std::error::Error for Unlockable {}

/// Each of `entries` as the `lockable` paths it names, sorted and once each:
/// a glob (`*` and `?` within a name, `**` across folders) expands against
/// `lockable`, and a plain path must be one of them. Fails naming the first
/// entry that names none.
pub fn expand(entries: &[String], lockable: &BTreeSet<String>) -> Result<Vec<String>, Unlockable> {
    let mut paths = BTreeSet::new();
    for entry in entries {
        let pattern: Vec<&str> = entry.split('/').collect();
        let named: Vec<&String> = lockable
            .iter()
            .filter(|path| glob_matches(&pattern, &path.split('/').collect::<Vec<_>>()))
            .collect();
        if named.is_empty() {
            return Err(Unlockable {
                entry: entry.clone(),
            });
        }
        paths.extend(named.into_iter().cloned());
    }
    Ok(paths.into_iter().collect())
}

fn glob_matches(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| glob_matches(rest, &path[skip..])),
        Some((first, rest)) => path
            .split_first()
            .is_some_and(|(name, left)| name_matches(first, name) && glob_matches(rest, left)),
    }
}

fn name_matches(pattern: &str, name: &str) -> bool {
    fn from(pattern: &[char], name: &[char]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some(('*', rest)) => (0..=name.len()).any(|skip| from(rest, &name[skip..])),
            Some((&c, rest)) => name
                .split_first()
                .is_some_and(|(&n, left)| (c == '?' || c == n) && from(rest, left)),
        }
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    from(&pattern, &name)
}

/// The files `repo`'s main checkout tracks that its `.gitattributes` mark
/// `lockable`.
pub fn lockable_paths(repo: &Path) -> Result<BTreeSet<String>> {
    let listed = git_output(repo, &["ls-files", "-z"], None)?;
    marked_lockable(repo, listed)
}

/// Which repos track `lockable` files, scanned again only once a repo's
/// `HEAD` moves: an uncommitted `.gitattributes` edit isn't seen till then.
#[derive(Default)]
pub struct LockableRepos {
    at_head: RefCell<HashMap<PathBuf, (Vec<u8>, bool)>>,
}

impl LockableRepos {
    pub fn has_lockable(&self, repo: &Path) -> Result<bool> {
        let head = git_output(repo, &["rev-parse", "HEAD"], None)?;
        if let Some((scanned, any)) = self.at_head.borrow().get(repo)
            && *scanned == head
        {
            return Ok(*any);
        }
        let any = !lockable_paths(repo)?.is_empty();
        self.at_head
            .borrow_mut()
            .insert(repo.to_path_buf(), (head, any));
        Ok(any)
    }
}

/// Whether `repo` tracks a `lockable` file, or a `.gitattributes` marking a
/// pattern `lockable` that no tracked file matches yet.
pub fn marks_lockable(repo: &Path) -> Result<bool> {
    if !lockable_paths(repo)?.is_empty() {
        return Ok(true);
    }
    let every_level = ":(glob)**/.gitattributes";
    let files = git_output(repo, &["ls-files", "-z", "--", every_level], None)?;
    Ok(files
        .split(|&b| b == 0)
        .filter(|file| !file.is_empty())
        .filter_map(|file| std::fs::read(repo.join(&*String::from_utf8_lossy(file))).ok())
        .any(|text| String::from_utf8_lossy(&text).lines().any(sets_lockable)))
}

/// Whether a `.gitattributes` line sets `lockable` on its pattern.
fn sets_lockable(line: &str) -> bool {
    let line = line.trim_start();
    !line.starts_with('#') && line.split_whitespace().skip(1).any(|a| a == "lockable")
}

/// Those of the NUL-separated `listed` paths that `repo`'s `.gitattributes` mark
/// `lockable`, whether or not the files exist.
fn marked_lockable(repo: &Path, listed: Vec<u8>) -> Result<BTreeSet<String>> {
    if listed.is_empty() {
        return Ok(BTreeSet::new());
    }
    let args = ["check-attr", "-z", "--stdin", "lockable"];
    Ok(set_paths(&git_output(repo, &args, Some(listed))?))
}

/// [`marked_lockable`], by the `.gitattributes` of `repo`'s `commit`. Read
/// through a throwaway index, as `check-attr --source` is new in git 2.40.
fn marked_lockable_at(repo: &Path, commit: &str, listed: Vec<u8>) -> Result<BTreeSet<String>> {
    if listed.is_empty() {
        return Ok(BTreeSet::new());
    }
    let dir = tempfile::tempdir().context("make a folder for a git index")?;
    let git = |args: &[&str], stdin| {
        let mut command = crate::worktree::git_command(repo, repo)?;
        command.env("GIT_INDEX_FILE", dir.path().join("index"));
        output_of(command, args, stdin)
    };
    git(&["read-tree", commit], None)?;
    let args = ["check-attr", "--cached", "-z", "--stdin", "lockable"];
    Ok(set_paths(&git(&args, Some(listed))?))
}

/// The paths `git check-attr -z` printed as having the attribute set.
fn set_paths(attrs: &[u8]) -> BTreeSet<String> {
    let fields: Vec<&[u8]> = attrs.split(|&b| b == 0).collect();
    fields
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|[_, _, value]| *value == b"set")
        .map(|[path, _, _]| String::from_utf8_lossy(path).into_owned())
        .collect()
}

fn git_output(repo: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>> {
    output_of(crate::worktree::git_command(repo, repo)?, args, stdin)
}

fn output_of(mut command: Command, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>> {
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("run git")?;
    let writer = stdin
        .zip(child.stdin.take())
        .map(|(bytes, mut pipe)| std::thread::spawn(move || pipe.write_all(&bytes)));
    let output = child.wait_with_output().context("run git")?;
    if let Some(writer) = writer {
        writer
            .join()
            .map_err(|_| anyhow!("git's stdin writer panicked"))?
            .context("write to git")?;
    }
    if !output.status.success() {
        bail!(
            "git {}: {}",
            crate::private_names::command(args, 1),
            crate::private_names::output(&output.stderr)
        );
    }
    Ok(output.stdout)
}

/// A lock as the LFS server lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerLock {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub locked_at: String,
}

/// What asking the server for a lock got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Locked {
    Taken(ServerLock),
    /// Locking failed with `why`, and the path now has this lock, whoever
    /// took it: this very call may have, before it failed.
    Held {
        lock: ServerLock,
        why: String,
    },
}

/// One repo's LFS lock API, as one git user.
pub trait LockServer {
    /// The remote the locks are on: half the ledger's key.
    fn origin(&self) -> Result<String>;
    /// The git user the locks are taken as: the ledger's other half.
    fn user(&self) -> Result<String>;
    fn lock(&self, path: &str) -> Result<Locked>;
    fn unlock(&self, id: &str) -> Result<()>;
    fn list(&self, path: &str) -> Result<Vec<ServerLock>>;
    /// Whether git-lfs is installed.
    fn installed(&self) -> Result<()>;
    /// Whether the lock endpoint answers `git lfs locks --limit 1`.
    fn answers(&self) -> Result<()>;
    /// Each `lfs.locksverify` git config key set, a remote's
    /// `lfs.<url>.locksverify` included, with its value.
    fn verifies(&self) -> Result<Vec<(String, bool)>>;
    /// The locks the server lists as this git user's.
    fn ours(&self) -> Result<Vec<ServerLock>>;
}

/// The [`LockServer`] of each repo.
pub trait LockServers {
    fn at(&self, repo: &Path) -> Box<dyn LockServer>;
}

/// The real servers, through `git lfs` in each repo's main checkout.
pub struct GitLfs;

impl LockServers for GitLfs {
    fn at(&self, repo: &Path) -> Box<dyn LockServer> {
        Box::new(GitLfsAt {
            repo: repo.to_path_buf(),
        })
    }
}

struct GitLfsAt {
    repo: PathBuf,
}

#[derive(Deserialize)]
struct LfsLock {
    id: String,
    path: String,
    #[serde(default)]
    locked_at: String,
}

/// The lock `git lfs lock --json` printed: a one-item list, with no owner.
fn taken_lock(stdout: &[u8], owner: &str) -> Result<ServerLock> {
    let locks: Vec<LfsLock> =
        serde_json::from_slice(stdout).context("read git lfs lock's answer")?;
    let lock = locks
        .into_iter()
        .next()
        .context("git lfs lock answered with no lock")?;
    Ok(ServerLock {
        id: lock.id,
        path: lock.path,
        owner: owner.to_string(),
        locked_at: lock.locked_at,
    })
}

/// The locks on `path` among those `git lfs locks` printed as text, a
/// `<path>\t<owner>\tID:<id>` line each. Its `--json` form prints `[]` when it
/// can't reach the server.
///
/// git-lfs pads a path with trailing spaces, so a path that differs from
/// `path` only by those counts as `path`: a held lock never reads as free.
fn listed_locks(stdout: &str, path: &str) -> Result<Vec<ServerLock>> {
    let mut locks = vec![];
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [listed, owner, id] = fields[..] else {
            bail!(
                "can't read git lfs locks' line {:?}",
                crate::private_names::quoted(line)
            );
        };
        let id = id.trim().strip_prefix("ID:").with_context(|| {
            format!(
                "can't read git lfs locks' line {:?}",
                crate::private_names::quoted(line)
            )
        })?;
        let padding = listed.strip_prefix(path);
        if !padding.is_some_and(|rest| rest.bytes().all(|b| b == b' ')) {
            continue;
        }
        locks.push(ServerLock {
            id: id.to_string(),
            path: path.to_string(),
            owner: owner.trim().to_string(),
            locked_at: String::new(),
        });
    }
    Ok(locks)
}

impl GitLfsAt {
    fn lfs(&self, args: &[&str]) -> Result<Output> {
        let mut command = crate::worktree::git_command(&self.repo, &self.repo)?;
        command.arg("lfs").args(args);
        let timeout = crate::worktree::remote_timeout()?;
        crate::shell::run_within(&mut command, timeout)
            .with_context(|| format!("run git lfs {}", crate::private_names::command(args, 1)))?
            .with_context(|| {
                format!(
                    "git lfs {} timed out after {}",
                    crate::private_names::command(args, 1),
                    humantime::format_duration(timeout)
                )
            })
    }

    fn lfs_ok(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = self.lfs(args)?;
        if !output.status.success() {
            bail!(
                "git lfs {}: {}",
                crate::private_names::command(args, 1),
                crate::private_names::output(&output.stderr)
            );
        }
        Ok(output.stdout)
    }
}

impl LockServer for GitLfsAt {
    fn origin(&self) -> Result<String> {
        crate::worktree::origin_url(&self.repo)
    }

    fn user(&self) -> Result<String> {
        let name = crate::worktree::git(&self.repo, &["config", "--get", "user.name"])
            .context("git user.name, which keys the LFS lock ledger")?;
        Ok(name.trim().to_string())
    }

    fn lock(&self, path: &str) -> Result<Locked> {
        let user = self.user()?;
        let output = self.lfs(&["lock", "--json", path])?;
        if output.status.success() {
            return Ok(Locked::Taken(taken_lock(&output.stdout, &user)?));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let why = format!(
            "git lfs lock {path}: {}",
            crate::private_names::quoted(stderr.trim())
        );
        match self.list(path)?.into_iter().next() {
            Some(lock) => Ok(Locked::Held { lock, why }),
            None => bail!(why),
        }
    }

    fn unlock(&self, id: &str) -> Result<()> {
        self.lfs_ok(&["unlock", "--id", id]).map(drop)
    }

    fn list(&self, path: &str) -> Result<Vec<ServerLock>> {
        let out = self.lfs_ok(&["locks", "--path", path])?;
        listed_locks(&String::from_utf8_lossy(&out), path)
    }

    fn installed(&self) -> Result<()> {
        self.lfs_ok(&["version"]).map(drop)
    }

    fn answers(&self) -> Result<()> {
        self.lfs_ok(&["locks", "--limit", "1"]).map(drop)
    }

    fn verifies(&self) -> Result<Vec<(String, bool)>> {
        let mut command = crate::worktree::git_command(&self.repo, &self.repo)?;
        command.args([
            "config",
            "--type=bool",
            "--get-regexp",
            r"^lfs\..*locksverify$",
        ]);
        let output = command.output().context("run git config")?;
        // git config exits 1 when no key matches.
        if output.status.code() == Some(1) {
            return Ok(vec![]);
        }
        if !output.status.success() {
            bail!(
                "git config lfs.locksverify: {}",
                crate::private_names::output(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.rsplit_once(' '))
            .map(|(key, value)| (key.to_string(), value == "true"))
            .collect())
    }

    /// Asked only after [`LockServer::answers`], since `--json` prints no
    /// locks when the server can't be reached.
    fn ours(&self) -> Result<Vec<ServerLock>> {
        our_locks(&self.lfs_ok(&["locks", "--verify", "--json"])?)
    }
}

/// The `ours` half of what `git lfs locks --verify --json` printed.
fn our_locks(stdout: &[u8]) -> Result<Vec<ServerLock>> {
    let verified: Verified =
        serde_json::from_slice(stdout).context("read git lfs locks --verify's answer")?;
    Ok(verified
        .ours
        .into_iter()
        .map(|lock| ServerLock {
            id: lock.id,
            path: lock.path,
            owner: lock.owner.name,
            locked_at: lock.locked_at,
        })
        .collect())
}

/// What `git lfs locks --verify --json` prints.
#[derive(Deserialize)]
struct Verified {
    ours: Vec<OwnedLock>,
}

#[derive(Deserialize)]
struct OwnedLock {
    id: String,
    path: String,
    #[serde(default)]
    owner: Owner,
    #[serde(default)]
    locked_at: String,
}

#[derive(Default, Deserialize)]
struct Owner {
    #[serde(default)]
    name: String,
}

/// A lock the ledger records as loopherd's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub id: String,
    pub path: String,
    pub herd: String,
    pub member: String,
    pub taken: String,
    /// Due to unlock, with how many tries have failed so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releasing: Option<u32>,
    /// Asked about by [`ask_if_drained`], which so doesn't ask again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asked: bool,
}

impl Held {
    pub fn holder(&self) -> String {
        format!("{}/{}", self.herd, self.member)
    }

    /// Whether its unlock failed, too few times yet to be asked about for
    /// that, and [`ask_if_drained`] hasn't asked either.
    fn stranded(&self) -> bool {
        !self.asked && self.releasing.is_some_and(|tries| tries < UNLOCK_TRIES)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LedgerFile {
    origin: String,
    user: String,
    #[serde(default)]
    locks: Vec<Held>,
}

/// Another process held the ledger for a whole [`LEDGER_WAIT`]. Each server
/// call of a take has its own timeout, so a slow take can outlast that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "another take or release of this repo's LFS locks is in progress"
        )
    }
}

impl std::error::Error for Busy {}

/// The machine-wide record of the locks loopherd holds on one origin as one
/// git user, shared by every herd. It alone decides whose a lock is.
pub struct LockLedger {
    file: PathBuf,
    origin: String,
    user: String,
}

impl LockLedger {
    pub fn of(state: &Path, server: &dyn LockServer) -> Result<LockLedger> {
        let origin = server.origin().context("origin")?;
        let user = server.user().context("git user")?;
        let key = Sha256::digest(format!("{origin}\n{user}").as_bytes());
        let name: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        Ok(LockLedger {
            file: state.join("lfs-locks").join(format!("{name}.json")),
            origin,
            user,
        })
    }

    /// Every lock recorded, read under the ledger's lock.
    #[cfg(test)]
    pub fn held(&self) -> Result<Vec<Held>> {
        let _turn = self.turn()?;
        self.read()
    }

    fn turn(&self) -> Result<crate::lock::Lock> {
        self.turn_within(LEDGER_WAIT)
    }

    /// The ledger's lock, or [`Busy`] when another holds it past `wait`.
    fn turn_within(&self, wait: Duration) -> Result<crate::lock::Lock> {
        let mut name = self.file.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let path = self.file.with_file_name(name);
        let dir = path.parent().context("ledger has no folder")?;
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        crate::lock::Lock::wait(file, wait).map_err(|e| {
            let busy = e.kind() == std::io::ErrorKind::TimedOut;
            let e = anyhow::Error::new(e).context(format!("lock {}", path.display()));
            if busy { e.context(Busy) } else { e }
        })
    }

    fn read(&self) -> Result<Vec<Held>> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => {
                let ledger: LedgerFile = serde_json::from_str(&text)
                    .with_context(|| format!("read {}", self.file.display()))?;
                Ok(ledger.locks)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("read {}", self.file.display())),
        }
    }

    /// Whether any lock recorded now is one `is` picks.
    fn records(&self, is: impl Fn(&Held) -> bool) -> Result<bool> {
        let _turn = self.turn()?;
        Ok(self.read()?.iter().any(is))
    }

    fn write(&self, locks: &[Held]) -> Result<()> {
        let ledger = LedgerFile {
            origin: self.origin.clone(),
            user: self.user.clone(),
            locks: locks.to_vec(),
        };
        let text = serde_json::to_string_pretty(&ledger)?;
        crate::install_hook::write_atomically(&self.file, text.as_bytes())
    }
}

/// Who a lock is wanted for.
#[derive(Debug, Clone, Copy)]
pub struct Taker<'a> {
    pub herd: &'a str,
    pub member: &'a str,
}

impl Taker<'_> {
    fn holds(&self, held: &Held) -> bool {
        held.herd == self.herd && held.member == self.member
    }
}

/// A path someone else holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub path: String,
    /// `<herd>/<member>` from the ledger, else the server's owner name.
    pub holder: String,
    pub since: String,
    /// Locks taken before the refusal that wouldn't unlock, kept in the
    /// ledger, each with why.
    pub kept: Vec<String>,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let holder = crate::private_names::holder(&self.holder);
        write!(f, "{} is held by {holder}", self.path)?;
        if !self.since.is_empty() {
            write!(f, " since {}", self.since)?;
        }
        Ok(())
    }
}

/// What [`take_all`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taking {
    /// Every path is held for the taker; these locks are new.
    Taken(Vec<Held>),
    /// Nothing new is held: what was taken is released.
    Refused(Refusal),
}

/// Takes a lock on each of `paths` for `taker`, in sorted path order, and
/// records each in the ledger. A path the taker holds already is kept as is.
/// All or nothing: on a path held elsewhere, or a failure, the locks this
/// call took are released by id.
///
/// Held elsewhere is a path the ledger records for another member, or one
/// the server lists that the ledger doesn't record, whatever its owner's
/// name. A path that gets its lock only as locking it fails is held
/// elsewhere when that lock is another git user's; one that may be this git
/// user's is a failure naming its id, as the failed call may have taken it.
pub fn take_all(
    server: &dyn LockServer,
    state: &Path,
    paths: &[String],
    taker: Taker,
    now: SystemTime,
) -> Result<Taking> {
    take_all_within(server, state, paths, taker, now, LEDGER_WAIT)
}

fn take_all_within(
    server: &dyn LockServer,
    state: &Path,
    paths: &[String],
    taker: Taker,
    now: SystemTime,
    ledger_wait: Duration,
) -> Result<Taking> {
    let ledger = LockLedger::of(state, server)?;
    let _turn = ledger.turn_within(ledger_wait)?;
    let mut held = ledger.read()?;
    let mut taken = vec![];
    let sorted: BTreeSet<&String> = paths.iter().collect();
    for path in sorted {
        let step = take_one(server, &ledger, &mut held, path, taker, now);
        let refusal = match step {
            Ok(Step::Took(lock)) => {
                taken.push(lock);
                continue;
            }
            Ok(Step::Kept) => continue,
            Ok(Step::Refused(refusal)) => refusal,
            Err(e) => {
                let kept = release_in(server, &ledger, &mut held, &taken);
                return Err(match kept.is_empty() {
                    true => e,
                    false => e.context(format!("and kept {}", kept.join("; "))),
                });
            }
        };
        let kept = release_in(server, &ledger, &mut held, &taken);
        return Ok(Taking::Refused(Refusal { kept, ..refusal }));
    }
    Ok(Taking::Taken(taken))
}

enum Step {
    Took(Held),
    Kept,
    Refused(Refusal),
}

fn take_one(
    server: &dyn LockServer,
    ledger: &LockLedger,
    held: &mut Vec<Held>,
    path: &str,
    taker: Taker,
    now: SystemTime,
) -> Result<Step> {
    let refused = |holder: String, since: &str| {
        Step::Refused(Refusal {
            path: path.to_string(),
            holder,
            since: since.to_string(),
            kept: vec![],
        })
    };
    let recorded = held.iter().position(|h| h.path == path);
    if let Some(other) = recorded.map(|at| &held[at]).filter(|h| !taker.holds(h)) {
        return Ok(refused(other.holder(), &other.taken));
    }
    let listed = server.list(path)?;
    if let Some(at) = recorded {
        if listed.iter().any(|l| l.id == held[at].id) {
            return Ok(Step::Kept);
        }
        let stale = held.remove(at);
        ledger
            .write(held)
            .with_context(|| format!("drop {path}'s lock {}, gone from the server", stale.id))?;
    }
    let unrecorded = |lock: &ServerLock| refused(lock.owner.clone(), &lock.locked_at);
    if let Some(listed) = listed.first() {
        return Ok(unrecorded(listed));
    }
    let lock = match server.lock(path) {
        Ok(Locked::Taken(lock)) => lock,
        Ok(Locked::Held { lock, why }) => {
            return match maybe_granted(server, path, &lock) {
                Some(named) => Err(anyhow!(why).context(named)),
                None => Ok(unrecorded(&lock)),
            };
        }
        Err(e) => return Err(naming_any_grant(server, path, e)),
    };
    let entry = Held {
        id: lock.id.clone(),
        path: path.to_string(),
        herd: taker.herd.to_string(),
        member: taker.member.to_string(),
        taken: humantime::format_rfc3339_seconds(now).to_string(),
        releasing: None,
        asked: false,
    };
    held.push(entry.clone());
    if let Err(e) = ledger.write(held) {
        held.pop();
        let undone = server.unlock(&lock.id).err();
        let e = e.context(format!("record the lock on {path}"));
        return Err(match undone {
            None => e,
            Some(u) => e.context(format!("and {path}'s lock {} stays: {u:#}", lock.id)),
        });
    }
    Ok(Step::Took(entry))
}

/// `error`, from locking `path` when the server had listed no lock on it,
/// naming any lock of this git user's there now. That lock is never recorded
/// or unlocked, as another machine of this user may have taken it meanwhile.
fn naming_any_grant(server: &dyn LockServer, path: &str, error: anyhow::Error) -> anyhow::Error {
    let granted = match server.list(path) {
        Ok(listed) => listed.into_iter().next(),
        Err(e) => {
            return error.context(format!(
                "{path} may be locked with no ledger entry, as listing it failed ({e:#})"
            ));
        }
    };
    match granted.and_then(|lock| maybe_granted(server, path, &lock)) {
        Some(named) => error.context(named),
        None => error,
    }
}

/// What to say of `lock`, on `path` since locking it failed, when it is this
/// git user's or its owner can't be checked; `None` when it is another's.
fn maybe_granted(server: &dyn LockServer, path: &str, lock: &ServerLock) -> Option<String> {
    let owner = match server.ours() {
        Ok(ours) if ours.iter().any(|l| l.id == lock.id) => "this git user's".to_string(),
        Ok(_) => return None,
        Err(e) => format!(
            "{}'s, perhaps this git user's ({e:#})",
            crate::private_names::quoted(&lock.owner)
        ),
    };
    Some(format!(
        "{path} now has lock {id}, {owner}, with no ledger entry: unless another machine \
         took it, free it with `git lfs unlock --id {id}`",
        id = lock.id
    ))
}

/// Unlocks each of `locks` by id and drops it from the ledger; one that
/// won't unlock keeps its entry and is named with why.
fn release_in(
    server: &dyn LockServer,
    ledger: &LockLedger,
    held: &mut Vec<Held>,
    locks: &[Held],
) -> Vec<String> {
    let mut kept = vec![];
    for lock in locks {
        match server.unlock(&lock.id) {
            Ok(()) => held.retain(|h| h.id != lock.id),
            Err(e) => kept.push(format!("{} ({}): {e:#}", lock.path, lock.id)),
        }
    }
    if let Err(e) = ledger.write(held) {
        kept.push(format!("the ledger: {e:#}"));
    }
    kept
}

/// Releases `locks`, taken by [`take_all`] for a member that then never
/// started. Names each it kept.
pub fn release(server: &dyn LockServer, state: &Path, locks: &[Held]) -> Result<Vec<String>> {
    let ledger = LockLedger::of(state, server)?;
    let _turn = ledger.turn()?;
    let mut held = ledger.read()?;
    Ok(release_in(server, &ledger, &mut held, locks))
}

/// Who holds `path` and since when: `<herd>/<member>` from the ledger, else
/// the server's owner. `None` once it is free.
pub fn holder(
    server: &dyn LockServer,
    state: &Path,
    path: &str,
) -> Result<Option<(String, String)>> {
    let ledger = LockLedger::of(state, server)?;
    let recorded = {
        let _turn = ledger.turn()?;
        ledger.read()?
    };
    if let Some(held) = recorded.into_iter().find(|h| h.path == path) {
        return Ok(Some((held.holder(), held.taken)));
    }
    let listed = server.list(path)?.into_iter().next();
    Ok(listed.map(|lock| (lock.owner, lock.locked_at)))
}

/// How many failed unlocks of one lock before the human is asked.
const UNLOCK_TRIES: u32 = 3;

/// Why a member's locks are being freed.
pub enum Leaving<'a> {
    /// Its change is on the default branch: every lock goes.
    Merged,
    /// It ends without that: a lock its unmerged commits touch stays, and
    /// so does every lock not already due when those commits can't be read.
    Unmerged(&'a dyn Fn() -> Result<BTreeSet<String>>),
}

/// What freeing a member's locks did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Freed {
    pub unlocked: Vec<String>,
    /// Gone from the server already, so only their entries went.
    pub gone: Vec<Held>,
    /// Kept over unmerged work, for the human to decide.
    pub kept: Vec<Held>,
    /// Why the unmerged work couldn't be read, keeping every lock not already due.
    pub unread: Option<String>,
    /// Kept for the next round because the unlock failed, each with why.
    pub failed: Vec<(Held, String)>,
}

impl Freed {
    /// What to print, member `name`'s locks being freed.
    pub fn lines(&self, name: &str) -> Vec<String> {
        let mut lines = vec![];
        if !self.unlocked.is_empty() {
            lines.push(format!("unlocked for {name}: {}", self.unlocked.join(", ")));
        }
        for lock in &self.gone {
            lines.push(format!(
                "warning: {name}: {}'s lock {} is gone from the server; dropped its entry",
                lock.path, lock.id
            ));
        }
        for (lock, why) in &self.failed {
            let tries = lock.releasing.unwrap_or_default();
            lines.push(match tries < UNLOCK_TRIES {
                true => format!(
                    "warning: {name}: unlock {} ({}) failed, retried next round: {why}",
                    lock.path, lock.id
                ),
                false => format!(
                    "warning: {name}: unlock {} ({}) failed {tries} times, retried each round: {why}",
                    lock.path, lock.id
                ),
            });
        }
        lines.extend(self.question(name).map(|q| format!("question: {q}")));
        lines
    }

    /// What the human is asked: whether to unlock what unmerged work kept,
    /// and about each unlock that has just failed its third try.
    pub fn question(&self, name: &str) -> Option<String> {
        let mut asks = vec![];
        if !self.kept.is_empty() {
            let paths: Vec<&str> = self.kept.iter().map(|h| h.path.as_str()).collect();
            let ids: Vec<&str> = self.kept.iter().map(|h| h.id.as_str()).collect();
            let why = match &self.unread {
                Some(unread) => format!("its unmerged work couldn't be read ({unread})"),
                None => format!("{name}'s unmerged commits touch {}", paths.join(", ")),
            };
            asks.push(format!(
                "{why}, so loopherd kept its lock{} on {} (id {}). Unlock with `git lfs unlock --id <id>` once that work is merged or dropped, or keep {}?",
                plural(paths.len()),
                paths.join(", "),
                ids.join(", "),
                if paths.len() == 1 { "it" } else { "them" }
            ));
        }
        for (lock, why) in &self.failed {
            if lock.releasing == Some(UNLOCK_TRIES) {
                asks.push(format!(
                    "{name}'s unlock of {} ({}) failed {UNLOCK_TRIES} times: {why}. loopherd retries it each round; free it by hand with `git lfs unlock --id {}`?",
                    lock.path, lock.id, lock.id
                ));
            }
        }
        (!asks.is_empty()).then(|| asks.join(" "))
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Frees the locks the ledger records for `holder`, by recorded id: all of
/// them when it merged, else those its unmerged commits don't touch. A lock
/// the server no longer has drops its entry; one whose unlock fails stays,
/// due, for [`retry`]. Locks the ledger doesn't record are never touched.
///
/// Reading the unmerged commits asks origin, so it is done before the
/// ledger is locked for the unlocks.
pub fn free(
    server: &dyn LockServer,
    state: &Path,
    holder: Taker,
    leaving: Leaving,
) -> Result<Freed> {
    let ledger = LockLedger::of(state, server)?;
    let mut freed = Freed::default();
    if !ledger.records(|h| holder.holds(h))? {
        return Ok(freed);
    }
    let unmerged = match leaving {
        Leaving::Merged => Some(BTreeSet::new()),
        Leaving::Unmerged(touched) => match touched() {
            Ok(touched) => Some(touched),
            Err(e) => {
                freed.unread = Some(format!("{e:#}"));
                None
            }
        },
    };
    let protects = |path: &String| unmerged.as_ref().is_none_or(|paths| paths.contains(path));
    let _turn = ledger.turn()?;
    let mut held = ledger.read()?;
    let theirs = held.iter().filter(|h| holder.holds(h)).cloned();
    let (kept, due): (Vec<Held>, Vec<Held>) =
        theirs.partition(|h| h.releasing.is_none() && protects(&h.path));
    freed.kept = kept;
    unlock_due(server, &mut held, &due, &mut freed);
    ledger.write(&held)?;
    Ok(freed)
}

/// Tries again each lock of `herd`'s members whose unlock failed before.
/// Returns what it did per member.
pub fn retry(server: &dyn LockServer, state: &Path, herd: &str) -> Result<Vec<(String, Freed)>> {
    let ledger = LockLedger::of(state, server)?;
    let _turn = ledger.turn()?;
    let mut held = ledger.read()?;
    let due: Vec<Held> = held
        .iter()
        .filter(|h| h.herd == herd && h.releasing.is_some())
        .cloned()
        .collect();
    let mut members: Vec<(String, Freed)> = vec![];
    for lock in due {
        let at = match members.iter().position(|(m, _)| *m == lock.member) {
            Some(at) => at,
            None => {
                members.push((lock.member.clone(), Freed::default()));
                members.len() - 1
            }
        };
        unlock_due(server, &mut held, &[lock], &mut members[at].1);
    }
    if !members.is_empty() {
        ledger.write(&held)?;
    }
    Ok(members)
}

/// Unlocks each of `due` by id, dropping its entry from `held` when it
/// unlocks or the server no longer lists it, else counting the failure.
fn unlock_due(server: &dyn LockServer, held: &mut Vec<Held>, due: &[Held], freed: &mut Freed) {
    for lock in due {
        let why = match server.unlock(&lock.id) {
            Ok(()) => {
                held.retain(|h| h.id != lock.id);
                freed.unlocked.push(lock.path.clone());
                continue;
            }
            Err(e) => format!("{e:#}"),
        };
        let listed = server.list(&lock.path);
        if listed.is_ok_and(|listed| !listed.iter().any(|l| l.id == lock.id)) {
            held.retain(|h| h.id != lock.id);
            freed.gone.push(lock.clone());
            continue;
        }
        let tries = lock.releasing.unwrap_or_default() + 1;
        let mut kept = lock.clone();
        kept.releasing = Some(tries);
        if let Some(entry) = held.iter_mut().find(|h| h.id == lock.id) {
            entry.releasing = Some(tries);
        }
        freed.failed.push((kept, why));
    }
}

/// Whether any herd on this machine has recorded a lock, so a member
/// leaving may hold one. With none, no server or git is asked.
fn any_recorded(state: &Path) -> bool {
    let Ok(files) = std::fs::read_dir(state.join("lfs-locks")) else {
        return false;
    };
    files
        .flatten()
        .any(|f| f.path().extension().is_some_and(|e| e == "json"))
}

/// Every lock recorded as `herd`'s, on any origin. Asks no server.
pub fn recorded_for(state: &Path, herd: &str) -> Result<Vec<Held>> {
    let dir = state.join("lfs-locks");
    let files = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        files => files.with_context(|| format!("read {}", dir.display()))?,
    };
    let mut held = vec![];
    for file in files {
        let path = file
            .with_context(|| format!("read {}", dir.display()))?
            .path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let read = || format!("read {}", path.display());
        let text = std::fs::read_to_string(&path).with_context(read)?;
        let ledger: LedgerFile = serde_json::from_str(&text).with_context(read)?;
        held.extend(ledger.locks.into_iter().filter(|h| h.herd == herd));
    }
    Ok(held)
}

/// Whether the ledger records a lock for `record`; when it can't be read,
/// yes, so a caller reads what it needs to keep the locks safe.
pub fn holds_any(servers: &dyn LockServers, state: &Path, record: &AgentRecord) -> bool {
    holds(servers, state, record, |_| true)
}

/// Whether the ledger records a lock of `record` that isn't due to unlock,
/// as one kept over unmerged work isn't; when it can't be read, yes.
pub fn holds_kept(servers: &dyn LockServers, state: &Path, record: &AgentRecord) -> bool {
    holds(servers, state, record, |h| h.releasing.is_none())
}

fn holds(
    servers: &dyn LockServers,
    state: &Path,
    record: &AgentRecord,
    is: impl Fn(&Held) -> bool,
) -> bool {
    if !any_recorded(state) {
        return false;
    }
    let holder = Taker {
        herd: record.herd.as_deref().unwrap_or_default(),
        member: &record.name,
    };
    let server = servers.at(&record.repo);
    LockLedger::of(state, &*server)
        .and_then(|ledger| ledger.records(|h| holder.holds(h) && is(h)))
        .unwrap_or(true)
}

/// Whether `server`'s ledger records a lock for `holder`; when it can't be
/// read, yes, so the check that needs the lock says why it can't.
pub fn may_hold(server: &dyn LockServer, state: &Path, holder: Taker) -> bool {
    if !any_recorded(state) {
        return false;
    }
    LockLedger::of(state, server)
        .and_then(|ledger| ledger.records(|h| holder.holds(h)))
        .unwrap_or(true)
}

/// The paths `record`'s unmerged commits change, as
/// [`crate::worktree::unmerged_paths`] reads them.
pub fn unmerged_of(record: &AgentRecord) -> Result<BTreeSet<String>> {
    crate::worktree::unmerged_paths(
        &record.repo,
        record.worktree.as_deref(),
        record.branch.as_deref(),
    )
}

/// Frees the locks of `record`, a member leaving, as [`free`] does, and
/// puts any question for the human in its mailbox. Returns what to print.
pub fn free_leaving(
    servers: &dyn LockServers,
    state: &Path,
    mailboxes: &dyn Mailboxes,
    record: &AgentRecord,
    leaving: Leaving,
) -> Vec<String> {
    if !any_recorded(state) {
        return vec![];
    }
    let name = &record.name;
    let herd = record.herd.as_deref().unwrap_or_default();
    let holder = Taker { herd, member: name };
    let server = servers.at(&record.repo);
    match free(&*server, state, holder, leaving) {
        Ok(freed) => said(mailboxes, herd, name, &freed),
        Err(e) => vec![format!("warning: {name}: free its LFS locks: {e:#}")],
    }
}

/// Unlocks again what failed before for `herd`'s members, as [`retry`] does,
/// putting any question in the member's mailbox. Returns what to print.
pub fn retry_herd(
    servers: &dyn LockServers,
    state: &Path,
    mailboxes: &dyn Mailboxes,
    repo: &Path,
    herd: &str,
) -> Vec<String> {
    if !any_recorded(state) {
        return vec![];
    }
    match retry(&*servers.at(repo), state, herd) {
        Ok(members) => members
            .iter()
            .flat_map(|(name, freed)| said(mailboxes, herd, name, freed))
            .collect(),
        Err(e) => vec![format!("warning: {herd}: retry its LFS unlocks: {e:#}")],
    }
}

/// Whether [`ask_if_drained`] has a lock of `herd` to ask about once the herd
/// has no open worker. Asks no server.
pub fn has_stranded(state: &Path, herd: &str) -> Result<bool> {
    Ok(recorded_for(state, herd)?.iter().any(Held::stranded))
}

/// Whether [`ask_if_drained`] could still ask, in `repo`, about a lock of
/// `herd`: one taken under another origin or git user it never reads. When
/// `repo`'s own can't be read, yes, as a later try may. Asks no server.
pub fn may_ask(servers: &dyn LockServers, state: &Path, repo: &Path, herd: &str) -> bool {
    let theirs = |h: &Held| h.herd == herd && h.stranded();
    LockLedger::of(state, &*servers.at(repo))
        .and_then(|ledger| ledger.read())
        .map_or(true, |held| held.iter().any(theirs))
}

/// Asks the human, once each, about the locks of `herd` whose unlock failed
/// when it has no open worker left: with none, no later feed round may come
/// to retry them. Call it only once the feed that may follow has spawned
/// nothing, or none is due. Returns what to print.
pub fn ask_if_drained(
    servers: &dyn LockServers,
    state: &Path,
    mailboxes: &dyn Mailboxes,
    ledger: &dyn Ledger,
    repo: &Path,
    herd: &str,
) -> Vec<String> {
    // A watch asks each round, so most calls end here, with no git run or lock taken.
    if has_stranded(state, herd).is_ok_and(|stranded| !stranded) {
        return vec![];
    }
    let asked =
        ledger.entries().and_then(
            |entries| match crate::herd::has_open_worker(&entries, herd) {
                true => Ok(vec![]),
                false => ask_stranded(&*servers.at(repo), state, mailboxes, herd),
            },
        );
    asked.unwrap_or_else(|e| vec![format!("warning: {herd}: check its failed unlocks: {e:#}")])
}

/// Asks about the [stranded](Held::stranded) locks of `herd` in one question,
/// then records them as asked about. A question that can't be written leaves
/// them unasked; one written but not recorded isn't written again.
fn ask_stranded(
    server: &dyn LockServer,
    state: &Path,
    mailboxes: &dyn Mailboxes,
    herd: &str,
) -> Result<Vec<String>> {
    let ledger = LockLedger::of(state, server)?;
    let _turn = ledger.turn()?;
    let mut held = ledger.read()?;
    let theirs = |h: &&mut Held| h.herd == herd && h.stranded();
    let mut locks: Vec<&mut Held> = held.iter_mut().filter(theirs).collect();
    if locks.is_empty() {
        return Ok(vec![]);
    }
    let named: Vec<String> = locks
        .iter()
        .map(|h| format!("{}'s {} ({})", h.member, h.path, h.id))
        .collect();
    let text = format!(
        "{herd} has no open worker left, so no feed may come to retry its failed unlock{} of {}. Free by hand with `git lfs unlock --id <id>`, or run `loopherd feed {herd}` to retry?",
        plural(locks.len()),
        named.join(", ")
    );
    let mut lines = vec![format!("question: {text}")];
    let entry = Entry::new(SystemTime::now(), Body::Question { text });
    let mailbox = mailbox(herd);
    // It names its locks by id, so the same text is the same question.
    let there = |entries: &[Entry]| entries.iter().any(|e| e.body == entry.body);
    if let Err(e) = mailboxes.append_unless(&mailbox, &entry, &there) {
        lines.push(format!("warning: ask in {mailbox}: {e:#}"));
        return Ok(lines);
    }
    locks.iter_mut().for_each(|lock| lock.asked = true);
    if let Err(e) = ledger.write(&held) {
        lines.push(format!("warning: {herd}: record its locks as asked: {e:#}"));
    }
    Ok(lines)
}

/// The mailbox where `herd`'s lock questions wait for its lead's watch, or
/// the shepherd's when no lead runs: the member who left is retired, so no
/// watch reads its own. No member is named so, as a name holds no `+`.
pub fn mailbox(herd: &str) -> String {
    format!("locks+{herd}")
}

/// The herd whose [`mailbox`] is `name`, if it is one.
pub fn herd_of_mailbox(name: &str) -> Option<&str> {
    name.strip_prefix("locks+")
}

fn said(mailboxes: &dyn Mailboxes, herd: &str, name: &str, freed: &Freed) -> Vec<String> {
    let mut lines = freed.lines(name);
    if let Some(text) = freed.question(name) {
        lines.extend(ask(mailboxes, herd, text));
    }
    lines
}

/// Puts question `text` in `herd`'s lock mailbox. Returns a warning if it can't.
fn ask(mailboxes: &dyn Mailboxes, herd: &str, text: String) -> Option<String> {
    let entry = Entry::new(SystemTime::now(), Body::Question { text });
    let mailbox = mailbox(herd);
    let asked = mailboxes.append(&mailbox, &entry);
    asked
        .err()
        .map(|e| format!("warning: ask in {mailbox}: {e:#}"))
}

/// What a herd's card wants locked, ready to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    Nothing,
    Paths(Vec<String>),
}

/// The lockable paths `card` names in `repo`. A card with no `locks:` line,
/// or a repo with no `lockable` paths, wants nothing.
pub fn wanted_in(card: &str, repo: &Path) -> Result<Wanted> {
    if !card.lines().any(names_locks) {
        return Ok(Wanted::Nothing);
    }
    let lockable = lockable_paths(repo).context("lockable paths")?;
    if lockable.is_empty() {
        return Ok(Wanted::Nothing);
    }
    Ok(Wanted::Paths(expand(&wanted(card)?, &lockable)?))
}

/// Takes the lockable paths `entry` names in `repo` for `taker`, a member
/// already running, as [`take_all`] does, and returns them; or, at once,
/// the refusal of one held elsewhere.
pub fn lock_more(
    server: &dyn LockServer,
    state: &Path,
    repo: &Path,
    entry: &str,
    taker: Taker,
    now: SystemTime,
) -> Result<Result<Vec<String>, Refusal>> {
    let entries = wanted(&format!("{LINE} {entry}")).map_err(|_| {
        anyhow!("{entry} isn't a path in the repo: give it relative to the repo root")
    })?;
    let lockable = lockable_paths(repo).context("lockable paths")?;
    let paths = expand(&entries, &lockable)?;
    Ok(match take_all(server, state, &paths, taker, now)? {
        Taking::Taken(_) => Ok(paths),
        Taking::Refused(refusal) => Err(refusal),
    })
}

/// The paths `sha` changes since it left `base` in `repo`, adds aside,
/// that the `.gitattributes` of `base` or of `tree`, the two merged, mark
/// `lockable`, so `sha` can't unmark a path it edits, and the ledger doesn't
/// record as held by `taker`: every one of them when no member is known.
/// Asks the ledger nothing when no changed path is lockable.
pub fn unheld(
    server: &dyn LockServer,
    state: &Path,
    repo: &Path,
    tree: &Path,
    (base, sha): (&str, &str),
    taker: Option<Taker>,
) -> Result<Vec<String>> {
    let range = format!("{base}...{sha}");
    let changed = git_output(
        repo,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=a",
            &range,
        ],
        None,
    )?;
    let mut lockable =
        marked_lockable_at(repo, base, changed.clone()).context("the base's lockable paths")?;
    lockable.extend(marked_lockable(tree, changed).context("lockable paths")?);
    if lockable.is_empty() {
        return Ok(vec![]);
    }
    let Some(taker) = taker else {
        return Ok(lockable.into_iter().collect());
    };
    let ledger = LockLedger::of(state, server).context("the LFS lock ledger")?;
    let held = {
        let _turn = ledger.turn()?;
        ledger.read()?
    };
    Ok(lockable
        .into_iter()
        .filter(|path| !held.iter().any(|h| &h.path == path && taker.holds(h)))
        .collect())
}

/// The locks the server lists as this git user's that the ledger has no
/// record of. loopherd never unlocks them (D299).
///
/// The server is never asked while the ledger is locked, as a slow answer
/// would keep every take, release and gate waiting (D494). So a listed lock
/// with no entry may have been released since: only one the server still
/// lists after the ledger was read is unrecorded.
pub fn unrecorded(server: &dyn LockServer, state: &Path) -> Result<Vec<ServerLock>> {
    let ledger = LockLedger::of(state, server).context("the LFS lock ledger")?;
    let mut locks = server.ours()?;
    let held = {
        let _turn = ledger.turn()?;
        ledger.read()?
    };
    locks.retain(|lock| !held.iter().any(|h| h.id == lock.id));
    if locks.is_empty() {
        return Ok(locks);
    }
    let still = server.ours()?;
    locks.retain(|lock| still.iter().any(|l| l.id == lock.id));
    Ok(locks)
}

/// How doctor and the watch name an [`unrecorded`] lock.
pub fn unrecorded_line(lock: &ServerLock) -> String {
    let taken = match lock.locked_at.is_empty() {
        true => "at an unknown time".to_string(),
        false => lock.locked_at.clone(),
    };
    format!(
        "LFS lock {} on {}, taken {taken}, is this git user's with no ledger entry: \
         it may be yours from another herd or machine",
        lock.id, lock.path
    )
}

#[cfg(test)]
pub mod fake {
    //! An LFS lock server in memory: any second lock of a path is a `409`,
    //! and only a lock's owner may unlock it.

    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct State {
        locks: Vec<ServerLock>,
        next: u32,
        calls: Vec<String>,
        on_lock: Option<Arc<dyn Fn() + Send + Sync>>,
        failing_unlocks: BTreeSet<String>,
        failing_lists: BTreeSet<String>,
        failing_locks: BTreeSet<String>,
        unanswered_locks: BTreeSet<String>,
        nonzero_locks: BTreeSet<String>,
        no_ours: bool,
        no_lfs: bool,
        unreachable: bool,
        verify: Vec<(String, bool)>,
    }

    #[derive(Clone)]
    pub struct FakeLfs {
        state: Arc<Mutex<State>>,
        origin: String,
    }

    impl FakeLfs {
        pub fn new(origin: &str) -> FakeLfs {
            FakeLfs {
                state: Arc::default(),
                origin: origin.to_string(),
            }
        }

        pub fn as_user(&self, user: &str) -> FakeUser {
            FakeUser {
                server: self.clone(),
                user: user.to_string(),
            }
        }

        pub fn locks(&self) -> Vec<ServerLock> {
            self.state.lock().unwrap().locks.clone()
        }

        pub fn calls(&self) -> Vec<String> {
            self.state.lock().unwrap().calls.clone()
        }

        /// Runs `hook` as each lock is granted.
        pub fn on_lock(&self, hook: impl Fn() + Send + Sync + 'static) {
            self.state.lock().unwrap().on_lock = Some(Arc::new(hook));
        }

        pub fn fail_unlock(&self, id: &str) {
            let mut state = self.state.lock().unwrap();
            state.failing_unlocks.insert(id.to_string());
        }

        pub fn fail_list(&self, path: &str) {
            let mut state = self.state.lock().unwrap();
            state.failing_lists.insert(path.to_string());
        }

        /// Locking `path` fails, and grants nothing.
        pub fn fail_lock(&self, path: &str) {
            let mut state = self.state.lock().unwrap();
            state.failing_locks.insert(path.to_string());
        }

        pub fn unfail_lock(&self, path: &str) {
            self.state.lock().unwrap().failing_locks.remove(path);
        }

        /// Locking `path` is granted, but its answer never arrives.
        pub fn grant_unanswered(&self, path: &str) {
            let mut state = self.state.lock().unwrap();
            state.unanswered_locks.insert(path.to_string());
        }

        /// Locking `path` is granted, but `git lfs lock` then exits non-zero,
        /// so the path's lock is read back by listing it.
        pub fn grant_then_exit_nonzero(&self, path: &str) {
            let mut state = self.state.lock().unwrap();
            state.nonzero_locks.insert(path.to_string());
        }

        pub fn fail_ours(&self) {
            self.state.lock().unwrap().no_ours = true;
        }

        /// As if git-lfs weren't installed.
        pub fn without_lfs(&self) {
            self.state.lock().unwrap().no_lfs = true;
        }

        /// As if the lock endpoint couldn't be reached.
        pub fn unreachable(&self) {
            self.state.lock().unwrap().unreachable = true;
        }

        /// Sets the git config key `key`, such as `lfs.locksverify`.
        pub fn set_verify(&self, key: &str, verify: bool) {
            let mut state = self.state.lock().unwrap();
            state.verify.push((key.to_string(), verify));
        }

        pub fn unfail_unlock(&self, id: &str) {
            self.state.lock().unwrap().failing_unlocks.remove(id);
        }

        /// Removes lock `id` as another client's `--force` would.
        pub fn lose(&self, id: &str) {
            self.state.lock().unwrap().locks.retain(|l| l.id != id);
        }
    }

    #[derive(Clone)]
    pub struct FakeUser {
        server: FakeLfs,
        user: String,
    }

    impl LockServer for FakeUser {
        fn origin(&self) -> Result<String> {
            Ok(self.server.origin.clone())
        }

        fn user(&self) -> Result<String> {
            Ok(self.user.clone())
        }

        fn lock(&self, path: &str) -> Result<Locked> {
            let hook = {
                let mut state = self.server.state.lock().unwrap();
                state.calls.push(format!("lock {path}"));
                if state.failing_locks.contains(path) {
                    bail!("500: lock {path} failed");
                }
                if let Some(existing) = state.locks.iter().find(|l| l.path == path) {
                    return Ok(Locked::Held {
                        lock: existing.clone(),
                        why: format!("git lfs lock {path}: exit 2"),
                    });
                }
                state.next += 1;
                let lock = ServerLock {
                    id: format!("L{}", state.next),
                    path: path.to_string(),
                    owner: self.user.clone(),
                    locked_at: format!("2026-12-17T10:00:{:02}Z", state.next),
                };
                state.locks.push(lock);
                state.on_lock.clone()
            };
            if let Some(hook) = hook {
                hook();
            }
            let state = self.server.state.lock().unwrap();
            if state.unanswered_locks.contains(path) {
                bail!("git lfs lock {path} timed out");
            }
            if state.nonzero_locks.contains(path) {
                let listed = state.locks.iter().find(|l| l.path == path);
                return Ok(Locked::Held {
                    lock: listed.unwrap().clone(),
                    why: format!("git lfs lock {path}: exit 2"),
                });
            }
            Ok(Locked::Taken(state.locks.last().unwrap().clone()))
        }

        fn unlock(&self, id: &str) -> Result<()> {
            let mut state = self.server.state.lock().unwrap();
            state.calls.push(format!("unlock {id}"));
            if state.failing_unlocks.contains(id) {
                bail!("500: unlock {id} failed");
            }
            let Some(at) = state.locks.iter().position(|l| l.id == id) else {
                bail!("404: no lock {id}");
            };
            if state.locks[at].owner != self.user {
                bail!("403: {id} is {}'s", state.locks[at].owner);
            }
            state.locks.remove(at);
            Ok(())
        }

        fn list(&self, path: &str) -> Result<Vec<ServerLock>> {
            let mut state = self.server.state.lock().unwrap();
            state.calls.push(format!("list {path}"));
            if state.failing_lists.contains(path) {
                bail!("500: list {path} failed");
            }
            Ok(state
                .locks
                .iter()
                .filter(|l| l.path == path)
                .cloned()
                .collect())
        }

        fn installed(&self) -> Result<()> {
            match self.server.state.lock().unwrap().no_lfs {
                true => bail!("git: 'lfs' is not a git command"),
                false => Ok(()),
            }
        }

        fn answers(&self) -> Result<()> {
            let mut state = self.server.state.lock().unwrap();
            state.calls.push("answers".into());
            match state.unreachable {
                true => bail!("Error while retrieving locks: connection refused"),
                false => Ok(()),
            }
        }

        fn verifies(&self) -> Result<Vec<(String, bool)>> {
            Ok(self.server.state.lock().unwrap().verify.clone())
        }

        fn ours(&self) -> Result<Vec<ServerLock>> {
            let mut state = self.server.state.lock().unwrap();
            state.calls.push("ours".into());
            if state.no_ours {
                bail!("500: verify failed");
            }
            Ok(state
                .locks
                .iter()
                .filter(|l| l.owner == self.user)
                .cloned()
                .collect())
        }
    }

    /// A git repo holding `files`, committed on `main`.
    pub fn committed_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        commit_files(repo.path(), files);
        repo
    }

    /// Makes `dir` a git repo with `files` committed on `main`.
    pub fn commit_files(dir: &Path, files: &[(&str, &str)]) {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        git(&["init", "--quiet", "-b", "main"]);
        for (path, text) in files {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "files"]);
    }

    impl LockServers for FakeUser {
        fn at(&self, _: &Path) -> Box<dyn LockServer> {
            Box::new(self.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeLfs, FakeUser, committed_repo};
    use super::*;
    use crate::worktree::unmerged_paths;

    const NOW: Duration = Duration::from_secs(1_797_000_000);

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + NOW
    }

    #[test]
    fn a_lock_whose_owner_cant_be_checked_names_nothing_private_in_an_answer() {
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");
        let server = FakeLfs::new("https://git.example/app");
        server.fail_ours();
        let lock = ServerLock {
            id: "L1".into(),
            path: "a".into(),
            owner: "machine".into(),
            locked_at: String::new(),
        };

        let said = crate::private_names::answering(&answer, || {
            maybe_granted(&server.as_user("me"), "a", &lock).unwrap()
        });

        let owner = "a now has lock L1, [private]'s, perhaps this git user's";
        assert!(said.starts_with(owner), "{said}");
    }

    #[test]
    fn an_answer_shows_of_an_lfs_calls_arguments_only_the_command() {
        let root = committed_repo(&[("a", "x")]);
        let repo = root.path().to_path_buf();
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");

        let said = crate::private_names::answering(&answer, || {
            let lfs = GitLfsAt { repo: repo.clone() };
            let locks = lfs.lfs_ok(&["nonsense", "machine/x"]).unwrap_err();
            let listed = git_output(&repo, &["cat-file", "blob", "machine"], None).unwrap_err();
            format!("{locks:#}\n{listed:#}")
        });

        assert!(said.starts_with("git lfs nonsense: "), "{said}");
        assert!(said.contains("\ngit cat-file: fatal: "), "{said}");
        assert!(!said.contains("machine"), "{said}");
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_what_git_lfs_lists_and_git_config_says() {
        let root = committed_repo(&[("a", "x")]);
        let key = ["config", "lfs.machine.locksverify", "perhaps"];
        crate::worktree::testing::git(root.path(), &key).unwrap();
        let lfs = GitLfsAt {
            repo: root.path().to_path_buf(),
        };
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");

        let said = crate::private_names::answering(&answer, || {
            let listed = |line| listed_locks(line, "a").map(drop).unwrap_err();
            let unrun = lfs.lfs(&["locks", "machine\0"]).map(drop).unwrap_err();
            [
                listed("a\tmachine"),
                listed("a\tmachine\t7"),
                unrun,
                lfs.verifies().unwrap_err(),
            ]
            .map(|e| e.to_string())
        });

        let unread = "can't read git lfs locks' line \"a\\t[private]";
        assert_eq!(said[0], format!("{unread}\""));
        assert_eq!(said[1], format!("{unread}\\t7\""));
        assert_eq!(said[2], "run git lfs locks");
        let verifies = &said[3];
        assert!(
            verifies.starts_with("git config lfs.locksverify: fatal: "),
            "{verifies}"
        );
        assert!(
            verifies.contains("'lfs.[private].locksverify'"),
            "{verifies}"
        );
    }

    #[cfg(unix)]
    const FAKE_LFS: &str = "LOOPHERD_TEST_FAKE_GIT_LFS";

    /// What `git lfs` prints as it fails, and one that hangs, in a child whose
    /// PATH holds only git and a stand-in for git-lfs.
    #[cfg(unix)]
    #[test]
    fn an_answer_cuts_a_private_name_from_what_git_lfs_says() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let git = crate::on_path("git").unwrap();
        std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
        let script = "#!/bin/sh\ncase \"$1\" in\nlocks) exit 0 ;;\n\
                      hang) exec /bin/sleep 20 ;;\nesac\n\
                      echo 'no name on machine' >&2\nexit 1\n";
        crate::test_fakes::executable(&bin.join("git-lfs"), script);

        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "lfs_lock::tests::print_what_git_lfs_says_in_child",
            ])
            .env(FAKE_LFS, dir.path())
            .env("PATH", &bin)
            .env(crate::worktree::TIMEOUT_VAR, "1")
            .output()
            .unwrap();

        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let said: Vec<_> = (stdout.lines().filter(|l| l.starts_with("said: "))).collect();
        assert_eq!(
            said,
            [
                "said: git lfs unlock: no [private] on [private]",
                "said: git lfs lock a: no [private] on [private]",
                "said: git lfs hang timed out after 1s",
            ],
            "{out:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn print_what_git_lfs_says_in_child() {
        let Some(root) = std::env::var_os(FAKE_LFS) else {
            return;
        };
        let root = Path::new(&root);
        let answer = crate::private_names::tests::answer(root, "machine", "name", "");
        let repo = committed_repo(&[("a", "x")]);
        let user = ["config", "user.name", "me"];
        crate::worktree::testing::git(repo.path(), &user).unwrap();
        let lfs = GitLfsAt {
            repo: repo.path().to_path_buf(),
        };
        crate::private_names::answering(&answer, || {
            let said = |e: anyhow::Error| println!("said: {e}");
            said(lfs.unlock("7").unwrap_err());
            said(lfs.lock("a").map(drop).unwrap_err());
            said(lfs.lfs(&["hang", "machine"]).map(drop).unwrap_err());
        });
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn taker<'a>(herd: &'a str, member: &'a str) -> Taker<'a> {
        Taker { herd, member }
    }

    fn take(
        server: &dyn LockServer,
        state: &Path,
        paths: &[&str],
        herd: &str,
        member: &str,
    ) -> Taking {
        take_all(server, state, &strings(paths), taker(herd, member), now()).unwrap()
    }

    fn ledger(state: &Path, server: &dyn LockServer) -> Vec<Held> {
        LockLedger::of(state, server).unwrap().held().unwrap()
    }

    fn holders(server: &FakeLfs) -> Vec<(String, String)> {
        server
            .locks()
            .into_iter()
            .map(|l| (l.path, l.owner))
            .collect()
    }

    #[test]
    fn a_locks_line_lists_its_paths_and_globs_in_order() {
        let card = "## Goal\nx\n\nlocks: art/hero.psd, levels/*.umap\r\nmore text\n";

        assert_eq!(
            wanted(card).unwrap(),
            strings(&["art/hero.psd", "levels/*.umap"])
        );
    }

    #[test]
    fn a_card_without_a_locks_line_wants_nothing() {
        assert_eq!(
            wanted("## Goal\nno locks here\nblocked-by: LH-1\n").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_misspelt_or_unsafe_locks_line_is_malformed() {
        for line in [
            "Locks: a.psd",
            " locks: a.psd",
            "LOCKS: a.psd",
            "locks:",
            "locks: a.psd,,b.psd",
            "locks: a.psd,",
            "locks: /etc/a.psd",
            "locks: ../a.psd",
            "locks: art/./a.psd",
            "locks: art//a.psd",
            "locks: art\\a.psd",
        ] {
            assert_eq!(
                wanted(&format!("x\n{line}\n")),
                Err(Malformed { line: line.into() }),
                "{line}"
            );
        }
    }

    #[test]
    fn a_glob_matches_within_a_name_and_double_star_across_folders() {
        let lockable = set(&["art/a.psd", "art/deep/b.psd", "art/c.png", "d.psd"]);
        let globbed = |entry: &str| expand(&strings(&[entry]), &lockable).ok();

        assert_eq!(globbed("art/*.psd"), Some(strings(&["art/a.psd"])));
        assert_eq!(
            globbed("art/**/*.psd"),
            Some(strings(&["art/a.psd", "art/deep/b.psd"]))
        );
        assert_eq!(
            globbed("**/*.psd"),
            Some(strings(&["art/a.psd", "art/deep/b.psd", "d.psd"]))
        );
        assert_eq!(
            globbed("art/?.p*"),
            Some(strings(&["art/a.psd", "art/c.png"]))
        );
    }

    #[test]
    fn expanding_sorts_and_dedups_and_refuses_an_entry_naming_nothing_lockable() {
        let lockable = set(&["b.psd", "a.psd"]);

        assert_eq!(
            expand(&strings(&["b.psd", "*.psd", "a.psd"]), &lockable).unwrap(),
            strings(&["a.psd", "b.psd"])
        );
        let err = expand(&strings(&["a.psd", "notes.txt"]), &lockable).unwrap_err();
        assert_eq!(
            err.to_string(),
            "notes.txt names no path .gitattributes marks lockable"
        );
        assert!(expand(&strings(&["*.umap"]), &lockable).is_err());
    }

    #[test]
    fn lockable_paths_are_the_tracked_files_gitattributes_marks_lockable() {
        let repo = committed_repo(&[
            (".gitattributes", "*.psd lockable\nart/keep.psd -lockable\n"),
            ("art/hero.psd", "x"),
            ("art/keep.psd", "x"),
            ("art/notes.txt", "x"),
            ("top.psd", "x"),
        ]);
        std::fs::write(repo.path().join("untracked.psd"), "x").unwrap();

        assert_eq!(
            lockable_paths(repo.path()).unwrap(),
            set(&["art/hero.psd", "top.psd"])
        );
    }

    #[test]
    fn a_card_in_a_repo_with_nothing_lockable_wants_nothing() {
        let repo = committed_repo(&[("a.psd", "x")]);

        assert_eq!(
            wanted_in("locks: a.psd\n", repo.path()).unwrap(),
            Wanted::Nothing
        );
    }

    #[test]
    fn a_malformed_locks_line_in_a_repo_with_nothing_lockable_wants_nothing() {
        let repo = committed_repo(&[("a.psd", "x")]);

        for card in ["Locks: a.psd\n", " locks: a.psd\n", "locks: ../a.psd\n"] {
            assert_eq!(
                wanted_in(card, repo.path()).unwrap(),
                Wanted::Nothing,
                "{card}"
            );
        }
    }

    #[test]
    fn a_members_own_lock_gone_from_the_server_is_dropped_and_not_kept() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "zpr-1");
        me.unlock("L1").unwrap();
        server.as_user("them").lock("a.psd").unwrap();

        let again = take(&me, state.path(), &["a.psd"], "h", "zpr-1");

        let Taking::Refused(refusal) = again else {
            panic!("{again:?}");
        };
        assert_eq!(refusal.holder, "them");
        assert_eq!(ledger(state.path(), &me), []);
    }

    #[test]
    fn a_members_own_lock_gone_from_a_free_path_is_taken_again() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "zpr-1");
        me.unlock("L1").unwrap();

        let again = take(&me, state.path(), &["a.psd"], "h", "zpr-1");

        let Taking::Taken(new) = again else {
            panic!("{again:?}");
        };
        assert_eq!(new[0].id, "L2");
        let recorded = ledger(state.path(), &me);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].id, "L2");
    }

    #[test]
    fn a_cards_locks_are_taken_in_sorted_path_order_and_each_recorded() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("git@host:o/r.git");
        let me = server.as_user("me");

        let taking = take(&me, state.path(), &["z.psd", "a.psd", "m.psd"], "h", "lh-1");

        let locks: Vec<String> = server
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("lock "))
            .collect();
        assert_eq!(locks, ["lock a.psd", "lock m.psd", "lock z.psd"]);
        let recorded = ledger(state.path(), &me);
        assert_eq!(taking, Taking::Taken(recorded.clone()));
        assert_eq!(
            recorded[0],
            Held {
                id: "L1".into(),
                path: "a.psd".into(),
                herd: "h".into(),
                member: "lh-1".into(),
                taken: humantime::format_rfc3339_seconds(now()).to_string(),
                releasing: None,
                asked: false,
            }
        );
        assert_eq!(recorded.len(), 3);
    }

    #[test]
    fn a_refusal_releases_by_id_what_the_card_took_and_holds_nothing() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let them = server.as_user("them");
        them.lock("m.psd").unwrap();
        let me = server.as_user("me");

        let taking = take(&me, state.path(), &["a.psd", "m.psd", "z.psd"], "h", "lh-1");

        assert_eq!(
            taking,
            Taking::Refused(Refusal {
                path: "m.psd".into(),
                holder: "them".into(),
                since: "2026-12-17T10:00:01Z".into(),
                kept: vec![],
            })
        );
        assert_eq!(holders(&server), [("m.psd".into(), "them".into())]);
        assert!(server.calls().contains(&"unlock L2".to_string()));
        assert!(!server.calls().contains(&"lock z.psd".to_string()));
        assert_eq!(ledger(state.path(), &me), []);
    }

    #[test]
    fn a_lock_that_wont_release_after_a_refusal_keeps_its_entry_and_is_named() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.as_user("them").lock("z.psd").unwrap();
        server.fail_unlock("L2");
        let me = server.as_user("me");

        let Taking::Refused(refusal) = take(&me, state.path(), &["a.psd", "z.psd"], "h", "m")
        else {
            panic!("taken");
        };

        assert_eq!(refusal.kept.len(), 1, "{refusal:?}");
        assert!(refusal.kept[0].starts_with("a.psd (L2): "), "{refusal:?}");
        let recorded = ledger(state.path(), &me);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].id, "L2");
    }

    fn take_error(server: &dyn LockServer, state: &Path, paths: &[&str]) -> String {
        let taking = take_all(server, state, &strings(paths), taker("h", "m"), now());
        format!("{:#}", taking.unwrap_err())
    }

    #[test]
    fn a_lock_granted_without_an_answer_is_named_by_id_and_the_rest_released() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_unanswered("b.psd");
        let me = server.as_user("me");

        let error = take_error(&me, state.path(), &["a.psd", "b.psd"]);

        assert_eq!(
            error,
            "b.psd now has lock L2, this git user's, with no ledger entry: unless another \
             machine took it, free it with `git lfs unlock --id L2`: git lfs lock b.psd timed out"
        );
        assert_eq!(holders(&server), [("b.psd".into(), "me".into())]);
        assert_eq!(ledger(state.path(), &me), []);
    }

    #[test]
    fn a_lock_granted_before_a_nonzero_exit_is_named_by_id_and_the_rest_released() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_then_exit_nonzero("b.psd");
        let me = server.as_user("me");

        let error = take_error(&me, state.path(), &["a.psd", "b.psd"]);

        assert_eq!(
            error,
            "b.psd now has lock L2, this git user's, with no ledger entry: unless another \
             machine took it, free it with `git lfs unlock --id L2`: git lfs lock b.psd: exit 2"
        );
        assert_eq!(holders(&server), [("b.psd".into(), "me".into())]);
        assert_eq!(ledger(state.path(), &me), []);
    }

    #[test]
    fn a_lock_another_user_got_before_a_nonzero_exit_is_held_elsewhere() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_then_exit_nonzero("a.psd");
        let raced = server.clone();
        server.on_lock(move || {
            raced.lose("L1");
            raced.on_lock(|| {});
            let _ = raced.as_user("them").lock("a.psd");
        });

        let taking = take(&server.as_user("me"), state.path(), &["a.psd"], "h", "m");

        let Taking::Refused(refusal) = taking else {
            panic!("{taking:?}");
        };
        assert_eq!(refusal.holder, "them");
    }

    #[test]
    fn a_lock_whose_owner_cant_be_checked_after_a_nonzero_exit_is_still_named() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_then_exit_nonzero("a.psd");
        server.fail_ours();

        let error = take_error(&server.as_user("me"), state.path(), &["a.psd"]);

        assert!(error.contains("unlock --id L1"), "{error}");
        assert!(error.contains("500: verify failed"), "{error}");
    }

    #[test]
    fn a_lock_another_user_got_as_ours_failed_is_not_named_as_ours() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_unanswered("a.psd");
        let raced = server.clone();
        server.on_lock(move || {
            raced.lose("L1");
            raced.on_lock(|| {});
            let _ = raced.as_user("them").lock("a.psd");
        });

        let error = take_error(&server.as_user("me"), state.path(), &["a.psd"]);

        assert_eq!(holders(&server), [("a.psd".into(), "them".into())]);
        assert_eq!(error, "git lfs lock a.psd timed out");
    }

    #[test]
    fn a_lock_whose_owner_cant_be_checked_after_a_failure_is_still_named() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_unanswered("a.psd");
        server.fail_ours();

        let error = take_error(&server.as_user("me"), state.path(), &["a.psd"]);

        assert!(error.contains("L1"), "{error}");
        assert!(error.contains("500: verify failed"), "{error}");
        assert!(error.contains("lock a.psd timed out"), "{error}");
    }

    #[test]
    fn a_path_that_cant_be_listed_after_its_lock_failed_may_be_locked() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.grant_unanswered("a.psd");
        let failing = server.clone();
        server.on_lock(move || failing.fail_list("a.psd"));

        let error = take_error(&server.as_user("me"), state.path(), &["a.psd"]);

        assert!(error.contains("a.psd may be locked"), "{error}");
        assert!(error.contains("500: list a.psd failed"), "{error}");
        assert!(error.contains("lock a.psd timed out"), "{error}");
    }

    #[test]
    fn a_list_or_lock_that_fails_releases_what_the_take_got() {
        for fail in [FakeLfs::fail_list, FakeLfs::fail_lock] {
            let state = tempfile::tempdir().unwrap();
            let server = FakeLfs::new("o");
            fail(&server, "b.psd");
            let me = server.as_user("me");

            let error = take_error(&me, state.path(), &["a.psd", "b.psd"]);

            assert!(error.starts_with("500: "), "{error}");
            assert_eq!(holders(&server), []);
            assert!(server.calls().contains(&"unlock L1".to_string()));
            assert_eq!(ledger(state.path(), &me), []);
        }
    }

    #[test]
    fn a_lock_that_wont_release_after_a_failure_keeps_its_entry_and_is_named() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.fail_lock("b.psd");
        server.fail_unlock("L1");
        let me = server.as_user("me");

        let error = take_error(&me, state.path(), &["a.psd", "b.psd"]);

        assert!(error.contains("kept a.psd (L1): "), "{error}");
        assert!(error.contains("500: lock b.psd failed"), "{error}");
        assert_eq!(ledger(state.path(), &me)[0].id, "L1");
    }

    #[test]
    fn a_second_taker_is_told_a_take_is_in_progress_and_takes_its_locks_once_it_ends() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let (locking, locked) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let finished = std::sync::Mutex::new(finished);
        server.on_lock(move || {
            locking.send(()).unwrap();
            let _ = finished.lock().unwrap().recv();
        });
        let second = || {
            let wait = Duration::from_millis(20);
            let paths = strings(&["b.psd"]);
            take_all_within(&me, state.path(), &paths, taker("h2", "m"), now(), wait)
        };

        let (first, meanwhile) = std::thread::scope(|threads| {
            let first = threads.spawn(|| take(&me, state.path(), &["a.psd"], "h1", "m"));
            locked.recv().unwrap();
            let meanwhile = second();
            drop(finish);
            (first.join().unwrap(), meanwhile)
        });
        server.on_lock(|| {});
        let retried = second().unwrap();

        let busy = meanwhile.unwrap_err();
        assert!(busy.is::<Busy>(), "{busy:#}");
        assert!(format!("{busy:#}").contains("in progress"), "{busy:#}");
        assert!(matches!(first, Taking::Taken(_)), "{first:?}");
        assert!(matches!(retried, Taking::Taken(_)), "{retried:?}");
        let recorded = ledger(state.path(), &me);
        let holders: Vec<String> = recorded.iter().map(Held::holder).collect();
        assert_eq!(holders, ["h1/m", "h2/m"]);
    }

    fn break_ledger_writes_once_locked(server: &FakeLfs, state: &Path) {
        let file = LockLedger::of(state, &server.as_user("me")).unwrap().file;
        server.on_lock(move || std::fs::create_dir_all(&file).unwrap());
    }

    #[test]
    fn a_lock_the_ledger_cant_record_is_unlocked() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        break_ledger_writes_once_locked(&server, state.path());

        let error = take_error(&server.as_user("me"), state.path(), &["a.psd"]);

        assert!(error.contains("record the lock on a.psd"), "{error}");
        assert_eq!(holders(&server), []);
    }

    #[test]
    fn a_lock_the_ledger_cant_record_that_wont_unlock_is_named() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        break_ledger_writes_once_locked(&server, state.path());
        server.fail_unlock("L1");

        let error = take_error(&server.as_user("me"), state.path(), &["a.psd"]);

        assert!(error.contains("a.psd's lock L1 stays"), "{error}");
        assert!(error.contains("record the lock on a.psd"), "{error}");
        assert_eq!(holders(&server), [("a.psd".into(), "me".into())]);
    }

    #[test]
    fn two_members_of_one_herd_on_one_file_the_second_is_refused_naming_the_first() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "lh-1");

        let second = take(&me, state.path(), &["a.psd"], "h", "lh-2");

        let Taking::Refused(refusal) = second else {
            panic!("{second:?}");
        };
        assert_eq!(refusal.holder, "h/lh-1");
        assert_eq!(
            refusal.to_string(),
            format!(
                "a.psd is held by h/lh-1 since {}",
                humantime::format_rfc3339_seconds(now())
            )
        );
        assert_eq!(holders(&server), [("a.psd".into(), "me".into())]);
        let recorded = ledger(state.path(), &me);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].member, "lh-1");
    }

    #[test]
    fn two_herds_of_one_git_user_on_one_file_the_second_is_refused_and_neither_unlocks_the_other() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["z.psd"], "art", "lh-1");

        let second = take(&me, state.path(), &["a.psd", "z.psd"], "levels", "lh-9");

        let Taking::Refused(refusal) = second else {
            panic!("{second:?}");
        };
        assert_eq!(refusal.holder, "art/lh-1");
        assert_eq!(holders(&server), [("z.psd".into(), "me".into())]);
        assert_eq!(server.locks()[0].id, "L1");
        let unlocks: Vec<String> = server
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("unlock"))
            .collect();
        assert_eq!(unlocks, ["unlock L2"]);
        let recorded = ledger(state.path(), &me);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].holder(), "art/lh-1");
    }

    #[test]
    fn a_lock_the_server_lists_that_the_ledger_lacks_is_held_elsewhere_even_as_this_user() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        me.lock("a.psd").unwrap();

        let taking = take(&me, state.path(), &["a.psd"], "h", "lh-1");

        let Taking::Refused(refusal) = taking else {
            panic!("{taking:?}");
        };
        assert_eq!(refusal.holder, "me");
        assert_eq!(server.locks().len(), 1);
        assert!(!server.calls().iter().any(|c| c.starts_with("unlock")));
    }

    #[test]
    fn a_409_on_a_path_the_server_didnt_list_is_held_elsewhere() {
        struct Racing(fake::FakeUser);
        impl LockServer for Racing {
            fn origin(&self) -> Result<String> {
                self.0.origin()
            }
            fn user(&self) -> Result<String> {
                self.0.user()
            }
            fn lock(&self, path: &str) -> Result<Locked> {
                self.0.lock(path)
            }
            fn unlock(&self, id: &str) -> Result<()> {
                self.0.unlock(id)
            }
            fn list(&self, _: &str) -> Result<Vec<ServerLock>> {
                Ok(vec![])
            }
            fn installed(&self) -> Result<()> {
                self.0.installed()
            }
            fn answers(&self) -> Result<()> {
                self.0.answers()
            }
            fn verifies(&self) -> Result<Vec<(String, bool)>> {
                self.0.verifies()
            }
            fn ours(&self) -> Result<Vec<ServerLock>> {
                self.0.ours()
            }
        }
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        server.as_user("them").lock("a.psd").unwrap();
        let me = Racing(server.as_user("me"));

        let taking = take(&me, state.path(), &["a.psd"], "h", "lh-1");

        let Taking::Refused(refusal) = taking else {
            panic!("{taking:?}");
        };
        assert_eq!(refusal.holder, "them");
    }

    #[test]
    fn a_member_retaking_a_path_it_holds_keeps_its_lock() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "lh-1");

        let again = take(&me, state.path(), &["a.psd", "b.psd"], "h", "lh-1");

        let Taking::Taken(new) = again else {
            panic!("{again:?}");
        };
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].path, "b.psd");
        assert_eq!(server.locks().len(), 2);
        assert_eq!(ledger(state.path(), &me).len(), 2);
    }

    #[test]
    fn each_origin_and_git_user_has_its_own_ledger() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "lh-1");

        assert_eq!(ledger(state.path(), &server.as_user("you")), []);
        assert_eq!(ledger(state.path(), &FakeLfs::new("p").as_user("me")), []);
        assert_eq!(ledger(state.path(), &me).len(), 1);
    }

    #[test]
    fn lock_more_takes_one_more_lock_for_a_running_member_through_the_same_ledger() {
        let repo = committed_repo(&[
            (".gitattributes", "*.psd lockable\n"),
            ("a.psd", "x"),
            ("b.psd", "x"),
        ]);
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "lh-1");

        let more = lock_more(
            &me,
            state.path(),
            repo.path(),
            "b.psd",
            taker("h", "lh-1"),
            now(),
        );

        assert_eq!(more.unwrap().unwrap(), strings(&["b.psd"]));
        let recorded: Vec<(String, String)> = ledger(state.path(), &me)
            .into_iter()
            .map(|h| (h.path.clone(), h.holder()))
            .collect();
        assert_eq!(
            recorded,
            [
                ("a.psd".into(), "h/lh-1".into()),
                ("b.psd".into(), "h/lh-1".into())
            ]
        );
    }

    #[test]
    fn lock_more_fails_fast_naming_the_holder_of_a_path_held_elsewhere() {
        let repo = committed_repo(&[(".gitattributes", "*.psd lockable\n"), ("a.psd", "x")]);
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "art", "lh-1");

        let refusal = lock_more(
            &me,
            state.path(),
            repo.path(),
            "a.psd",
            taker("h", "lh-2"),
            now(),
        )
        .unwrap()
        .unwrap_err();

        assert!(
            refusal
                .to_string()
                .starts_with("a.psd is held by art/lh-1 since "),
            "{refusal}"
        );
        assert_eq!(server.locks().len(), 1);
    }

    #[test]
    fn lock_more_refuses_a_path_that_isnt_lockable_or_in_the_repo() {
        let repo = committed_repo(&[(".gitattributes", "*.psd lockable\n"), ("a.psd", "x")]);
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let more = |entry: &str| {
            lock_more(
                &me,
                state.path(),
                repo.path(),
                entry,
                taker("h", "m"),
                now(),
            )
            .unwrap_err()
            .to_string()
        };

        assert_eq!(
            more("notes.txt"),
            "notes.txt names no path .gitattributes marks lockable"
        );
        assert!(more("../a.psd").starts_with("../a.psd isn't a path in the repo"));
        assert_eq!(server.calls(), Vec::<String>::new());
    }

    /// The ids and owners of the locks on `path` that `out` lists.
    fn locks_on(out: &str, path: &str) -> Vec<(String, String)> {
        let listed = listed_locks(out, path).unwrap();
        assert!(listed.iter().all(|l| l.path == path), "{listed:?}");
        listed.into_iter().map(|l| (l.id, l.owner)).collect()
    }

    fn lock(id: &str, owner: &str) -> (String, String) {
        (id.to_string(), owner.to_string())
    }

    #[test]
    fn git_lfs_locks_text_lines_read_as_path_owner_and_id() {
        let out = "a.bin          \tsnuedev            \tID:67673948\n\
                   art/my hero.psd\tKey SHA256:x (o/r)\tID:12\n\n";

        assert_eq!(locks_on(out, "a.bin"), [lock("67673948", "snuedev")]);
        assert_eq!(
            locks_on(out, "art/my hero.psd"),
            [lock("12", "Key SHA256:x (o/r)")]
        );
        assert_eq!(locks_on(out, "a"), []);
        assert!(listed_locks("a.bin snuedev 12\n", "a.bin").is_err());
    }

    #[test]
    fn a_lock_on_a_path_starting_with_a_space_is_listed_on_that_path_alone() {
        let out = " a.bin\tme\tID:7\n";

        assert_eq!(locks_on(out, " a.bin"), [lock("7", "me")]);
        assert_eq!(locks_on(out, "a.bin"), []);
    }

    #[test]
    fn a_lock_on_a_path_ending_with_a_space_is_listed_padded_or_not() {
        assert_eq!(locks_on("a.bin \tme\tID:7\n", "a.bin "), [lock("7", "me")]);

        let padded = "a.bin   \tme\tID:7\nlong.bin\tme\tID:8\n";
        assert_eq!(locks_on(padded, "a.bin "), [lock("7", "me")]);
    }

    #[test]
    fn a_listing_with_a_tab_in_a_path_is_refused() {
        assert!(listed_locks("a\tb.bin\tme\tID:7\n", "a\tb.bin").is_err());
    }

    #[test]
    fn git_lfs_lock_json_is_a_one_item_list_without_an_owner() {
        let out = br#"[{"id":"67673948","path":"a.bin","locked_at":"2026-12-17T18:15:38.67Z"}]"#;

        assert_eq!(
            taken_lock(out, "me").unwrap(),
            ServerLock {
                id: "67673948".into(),
                path: "a.bin".into(),
                owner: "me".into(),
                locked_at: "2026-12-17T18:15:38.67Z".into(),
            }
        );
        assert!(taken_lock(b"[]", "me").is_err());
    }

    #[test]
    fn release_unlocks_by_id_and_drops_the_entries() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let Taking::Taken(taken) = take(&me, state.path(), &["a.psd", "b.psd"], "h", "m") else {
            panic!("refused");
        };

        let kept = release(&me, state.path(), &taken).unwrap();

        assert_eq!(kept, Vec::<String>::new());
        assert_eq!(server.locks(), []);
        assert_eq!(ledger(state.path(), &me), []);
    }

    fn untouched() -> Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    fn free_merged(server: &dyn LockServer, state: &Path, member: &str) -> Freed {
        free(server, state, taker("h", member), Leaving::Merged).unwrap()
    }

    fn paths_of(locks: &[Held]) -> Vec<String> {
        locks.iter().map(|h| h.path.clone()).collect()
    }

    #[test]
    fn a_merged_member_has_its_locks_unlocked_by_recorded_id_and_its_entries_dropped() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd", "b.psd"], "h", "m");
        take(&me, state.path(), &["c.psd"], "h", "other");

        let freed = free_merged(&me, state.path(), "m");

        assert_eq!(freed.unlocked, strings(&["a.psd", "b.psd"]));
        assert_eq!(holders(&server), [("c.psd".into(), "me".into())]);
        assert_eq!(paths_of(&ledger(state.path(), &me)), strings(&["c.psd"]));
        let unlocks: Vec<String> = server
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("unlock"))
            .collect();
        assert_eq!(unlocks, strings(&["unlock L1", "unlock L2"]));
    }

    #[test]
    fn a_lock_the_ledger_doesnt_record_is_never_unlocked() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        me.lock("a.psd").unwrap();

        let freed = free_merged(&me, state.path(), "m");

        assert_eq!(freed, Freed::default());
        assert_eq!(holders(&server), [("a.psd".into(), "me".into())]);
        assert!(!server.calls().iter().any(|c| c.starts_with("unlock")));
    }

    #[test]
    fn an_unmerged_member_keeps_the_locks_its_commits_touch_and_frees_the_rest() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd", "b.psd"], "h", "m");
        let touched = || Ok(set(&["b.psd", "notes.txt"]));

        let freed = free(
            &me,
            state.path(),
            taker("h", "m"),
            Leaving::Unmerged(&touched),
        )
        .unwrap();

        assert_eq!(freed.unlocked, strings(&["a.psd"]));
        assert_eq!(paths_of(&freed.kept), strings(&["b.psd"]));
        assert_eq!(holders(&server), [("b.psd".into(), "me".into())]);
        assert_eq!(paths_of(&ledger(state.path(), &me)), strings(&["b.psd"]));
        assert!(
            freed
                .question("m")
                .unwrap()
                .contains("unmerged commits touch b.psd")
        );
    }

    #[test]
    fn an_unmerged_member_with_no_commits_on_its_locked_paths_frees_them_all() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");

        let freed = free(
            &me,
            state.path(),
            taker("h", "m"),
            Leaving::Unmerged(&untouched),
        )
        .unwrap();

        assert_eq!(freed.unlocked, strings(&["a.psd"]));
        assert_eq!(freed.question("m"), None);
        assert_eq!(server.locks(), []);
    }

    #[test]
    fn unmerged_work_that_cant_be_read_keeps_every_lock_and_asks() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        let unreadable = || bail!("no such branch");

        let freed = free(
            &me,
            state.path(),
            taker("h", "m"),
            Leaving::Unmerged(&unreadable),
        )
        .unwrap();

        assert_eq!(paths_of(&freed.kept), strings(&["a.psd"]));
        assert_eq!(holders(&server), [("a.psd".into(), "me".into())]);
        assert!(freed.question("m").unwrap().contains("no such branch"));
    }

    #[test]
    fn unmerged_work_is_read_without_holding_the_ledgers_lock() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        let ledger_is_free = || {
            LockLedger::of(state.path(), &me)?.turn_within(Duration::from_millis(50))?;
            Ok(set(&["a.psd"]))
        };

        let freed = free(
            &me,
            state.path(),
            taker("h", "m"),
            Leaving::Unmerged(&ledger_is_free),
        )
        .unwrap();

        assert_eq!(freed.unread, None);
        assert_eq!(paths_of(&freed.kept), strings(&["a.psd"]));
    }

    #[test]
    fn a_due_lock_stays_due_and_out_of_the_question_when_unmerged_work_cant_be_read() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd", "b.psd"], "h", "m");
        server.fail_unlock("L1");
        let touched = || Ok(set(&["b.psd"]));
        let unreadable = || bail!("no such branch");
        let leave = |leaving| free(&me, state.path(), taker("h", "m"), leaving).unwrap();
        leave(Leaving::Unmerged(&touched));

        let freed = leave(Leaving::Unmerged(&unreadable));

        assert_eq!(paths_of(&freed.kept), strings(&["b.psd"]));
        let question = freed.question("m").unwrap();
        assert!(question.contains("b.psd (id L2)"), "{question}");
        assert!(!question.contains("a.psd"), "{question}");
        let releasing: Vec<Option<u32>> = ledger(state.path(), &me)
            .iter()
            .map(|h| h.releasing)
            .collect();
        assert_eq!(releasing, [Some(2), None]);
    }

    #[test]
    fn a_member_with_no_locks_reads_no_unmerged_work() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        let never = || -> Result<BTreeSet<String>> { panic!("read unmerged work") };

        let freed = free(
            &me,
            state.path(),
            taker("h", "m"),
            Leaving::Unmerged(&never),
        )
        .unwrap();

        assert_eq!(freed, Freed::default());
    }

    #[test]
    fn a_failed_unlock_keeps_its_entry_and_is_retried_each_round_until_it_succeeds() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        server.fail_unlock("L1");

        let first = free_merged(&me, state.path(), "m");
        let second = retry(&me, state.path(), "h").unwrap();
        let third = retry(&me, state.path(), "h").unwrap();

        assert_eq!(first.failed.len(), 1);
        assert_eq!(first.failed[0].0.releasing, Some(1));
        assert_eq!(second[0].0, "m");
        assert_eq!(second[0].1.failed[0].0.releasing, Some(2));
        assert_eq!(third[0].1.failed[0].0.releasing, Some(3));
        assert_eq!(paths_of(&ledger(state.path(), &me)), strings(&["a.psd"]));
        assert_eq!(
            first.lines("m"),
            ["warning: m: unlock a.psd (L1) failed, retried next round: 500: unlock L1 failed"]
        );
        assert_eq!(first.question("m"), None);
        assert_eq!(second[0].1.question("m"), None);
        assert!(
            third[0]
                .1
                .question("m")
                .unwrap()
                .contains("m's unlock of a.psd (L1) failed 3 times")
        );

        server.unfail_unlock("L1");
        let fourth = retry(&me, state.path(), "h").unwrap();

        assert_eq!(fourth[0].1.unlocked, strings(&["a.psd"]));
        assert_eq!(ledger(state.path(), &me), []);
        assert_eq!(retry(&me, state.path(), "h").unwrap(), []);
    }

    /// The questions in herd `h`'s lock mailbox under `dir`.
    fn questions(dir: &Path) -> Vec<String> {
        let mailboxes = crate::report::FileMailboxes::at(dir);
        let (entries, _) = mailboxes.history(&mailbox("h")).unwrap();
        let text = |e: Entry| match e.body {
            Body::Question { text } => Some(text),
            _ => None,
        };
        entries.into_iter().filter_map(text).collect()
    }

    /// Asks as a feed that left herd `h` with no open worker does.
    fn ask_drained(me: &FakeUser, state: &Path, reports: &Path) -> Vec<String> {
        let mailboxes = crate::report::FileMailboxes::at(reports);
        let ledger = crate::ledger::MemLedger::default();
        ask_if_drained(me, state, &mailboxes, &ledger, Path::new("/r"), "h")
    }

    #[test]
    fn a_lock_is_marked_asked_only_once_its_question_is_written() {
        let state = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        server.fail_unlock("L1");
        free_merged(&me, state.path(), "m");
        let blocker = reports.path().join(mailbox("h"));
        std::fs::write(&blocker, "").unwrap();

        let failed = ask_drained(&me, state.path(), reports.path());

        assert!(
            failed
                .iter()
                .any(|l| l.starts_with("warning: ask in locks+h: ")),
            "{failed:?}"
        );
        assert!(!ledger(state.path(), &me)[0].asked);

        std::fs::remove_file(&blocker).unwrap();
        let asked = ask_drained(&me, state.path(), reports.path());

        let written = questions(reports.path());
        assert_eq!(written.len(), 1, "{asked:?}");
        assert_eq!(asked, [format!("question: {}", written[0])]);
        assert!(ledger(state.path(), &me)[0].asked);
        assert_eq!(ask_drained(&me, state.path(), reports.path()), strings(&[]));
        assert_eq!(questions(reports.path()), written);
    }

    #[test]
    fn a_question_written_but_not_marked_is_marked_without_being_written_again() {
        let state = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        server.fail_unlock("L1");
        free_merged(&me, state.path(), "m");
        let unmarked = LockLedger::of(state.path(), &me).unwrap();
        let before = unmarked.held().unwrap();
        ask_drained(&me, state.path(), reports.path());
        unmarked.write(&before).unwrap();

        ask_drained(&me, state.path(), reports.path());

        assert_eq!(questions(reports.path()).len(), 1);
        assert!(ledger(state.path(), &me)[0].asked);
    }

    #[test]
    fn a_retry_leaves_other_herds_and_locks_not_due_alone() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        take(&me, state.path(), &["b.psd"], "g", "n");
        server.fail_unlock("L2");
        free(&me, state.path(), taker("g", "n"), Leaving::Merged).unwrap();
        server.unfail_unlock("L2");

        assert_eq!(retry(&me, state.path(), "h").unwrap(), []);
        assert_eq!(holders(&server).len(), 2);
    }

    #[test]
    fn a_lock_the_server_no_longer_has_drops_its_entry_with_a_warning() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        server.lose("L1");

        let freed = free_merged(&me, state.path(), "m");

        assert_eq!(paths_of(&freed.gone), strings(&["a.psd"]));
        assert_eq!(ledger(state.path(), &me), []);
        assert_eq!(
            freed.lines("m"),
            ["warning: m: a.psd's lock L1 is gone from the server; dropped its entry"]
        );
    }

    fn commit_file(dir: &Path, file: &str, text: &str) {
        use crate::worktree::testing::git;
        std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        std::fs::write(dir.join(file), text).unwrap();
        git(dir, &["add", file]).unwrap();
        let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(
            dir,
            &[&who[..], &["commit", "--quiet", "-m", file]].concat(),
        )
        .unwrap();
    }

    #[test]
    fn unmerged_paths_are_those_a_branch_changes_that_the_default_branch_lacks() {
        use crate::worktree::testing::{git, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git(&repo, &["checkout", "--quiet", "-b", "feat/1"]).unwrap();
        commit_file(&repo, "art/a.psd", "mine");
        commit_file(&repo, "notes.txt", "n");
        git(&repo, &["push", "--quiet", "origin", "feat/1"]).unwrap();
        git(&repo, &["checkout", "--quiet", "main"]).unwrap();

        let touched = unmerged_paths(&repo, None, Some("feat/1")).unwrap();

        assert_eq!(touched, set(&["art/a.psd", "notes.txt"]));

        commit_file(&repo, "notes.txt", "n");
        git(&repo, &["push", "--quiet", "origin", "main"]).unwrap();

        let squashed = unmerged_paths(&repo, None, Some("feat/1")).unwrap();

        assert_eq!(squashed, set(&["art/a.psd"]));
        assert_eq!(
            unmerged_paths(&repo, None, Some("gone/9")).unwrap(),
            set(&[])
        );
    }

    #[test]
    fn unmerged_paths_count_commits_only_the_members_checkout_has() {
        use crate::worktree::testing::{git, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let checkout = root.path().join("m");
        let at = checkout.to_str().unwrap();
        git(&repo, &["worktree", "add", "--quiet", "--detach", at]).unwrap();
        commit_file(&checkout, "art/b.psd", "unpushed");

        let touched = unmerged_paths(&repo, Some(&checkout), None).unwrap();

        assert_eq!(touched, set(&["art/b.psd"]));
    }

    #[test]
    fn a_lock_of_this_user_the_ledger_has_no_record_of_is_unrecorded_and_left() {
        let state = tempfile::tempdir().unwrap();
        let server = FakeLfs::new("o");
        let me = server.as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "lh-1");
        me.lock("b.psd").unwrap();
        server.as_user("them").lock("c.psd").unwrap();

        let found = unrecorded(&me, state.path()).unwrap();

        assert_eq!(
            found.iter().map(unrecorded_line).collect::<Vec<_>>(),
            [
                "LFS lock L2 on b.psd, taken 2026-12-17T10:00:02Z, is this git user's with no \
                 ledger entry: it may be yours from another herd or machine"
            ]
        );
        assert_eq!(server.locks().len(), 3);
        assert!(!server.calls().iter().any(|c| c.starts_with("unlock")));
    }

    /// A user whose server is slow to list its locks: `asked` runs before it
    /// reads them, `answering` once it has, as other processes would meanwhile.
    struct SlowToList<'a> {
        me: &'a FakeUser,
        asked: &'a dyn Fn(),
        answering: &'a dyn Fn(),
    }

    impl LockServer for SlowToList<'_> {
        fn origin(&self) -> Result<String> {
            self.me.origin()
        }
        fn user(&self) -> Result<String> {
            self.me.user()
        }
        fn lock(&self, path: &str) -> Result<Locked> {
            self.me.lock(path)
        }
        fn unlock(&self, id: &str) -> Result<()> {
            self.me.unlock(id)
        }
        fn list(&self, path: &str) -> Result<Vec<ServerLock>> {
            self.me.list(path)
        }
        fn installed(&self) -> Result<()> {
            self.me.installed()
        }
        fn answers(&self) -> Result<()> {
            self.me.answers()
        }
        fn verifies(&self) -> Result<Vec<(String, bool)>> {
            self.me.verifies()
        }
        fn ours(&self) -> Result<Vec<ServerLock>> {
            (self.asked)();
            let listed = self.me.ours()?;
            (self.answering)();
            Ok(listed)
        }
    }

    /// Takes `a.psd` for `h/m`, waiting next to nothing for the ledger's turn.
    fn take_at_once(me: &FakeUser, state: &Path) -> Result<Taking> {
        let wait = Duration::from_millis(50);
        let paths = strings(&["a.psd"]);
        take_all_within(me, state, &paths, taker("h", "m"), now(), wait)
    }

    fn unrecorded_paths(server: &dyn LockServer, state: &Path) -> Vec<String> {
        let found = unrecorded(server, state).unwrap();
        found.into_iter().map(|l| l.path).collect()
    }

    #[test]
    fn a_ledgers_turn_is_free_while_a_slow_server_lists_this_users_locks() {
        let state = tempfile::tempdir().unwrap();
        let me = FakeLfs::new("o").as_user("me");
        me.lock("b.psd").unwrap();
        let turns = RefCell::new(vec![]);
        let another = || turns.borrow_mut().push(take_at_once(&me, state.path()));
        let slow = SlowToList {
            me: &me,
            asked: &another,
            answering: &another,
        };

        let found = unrecorded_paths(&slow, state.path());

        let turns = turns.into_inner();
        assert!(!turns.is_empty());
        assert!(turns.iter().all(Result::is_ok), "{turns:?}");
        assert_eq!(found, ["b.psd"], "a.psd was taken and recorded meanwhile");
    }

    #[test]
    fn a_lock_released_as_the_locks_are_listed_is_not_unrecorded() {
        let state = tempfile::tempdir().unwrap();
        let me = FakeLfs::new("o").as_user("me");
        take(&me, state.path(), &["a.psd"], "h", "m");
        let racing = SlowToList {
            me: &me,
            asked: &|| {},
            answering: &|| drop(free_merged(&me, state.path(), "m")),
        };

        assert_eq!(unrecorded(&racing, state.path()).unwrap(), []);
    }

    #[test]
    fn a_lock_taken_and_released_as_the_locks_are_listed_is_not_unrecorded() {
        let state = tempfile::tempdir().unwrap();
        let me = FakeLfs::new("o").as_user("me");
        me.lock("b.psd").unwrap();
        let racing = SlowToList {
            me: &me,
            asked: &|| drop(take_at_once(&me, state.path()).unwrap()),
            answering: &|| drop(free_merged(&me, state.path(), "m")),
        };

        assert_eq!(unrecorded_paths(&racing, state.path()), ["b.psd"]);
    }

    #[test]
    fn whether_a_repo_has_lockable_files_is_read_again_only_once_its_head_moves() {
        let repo = committed_repo(&[(".gitattributes", "*.psd binary\n"), ("a.psd", "x")]);
        let repos = LockableRepos::default();
        assert!(!repos.has_lockable(repo.path()).unwrap());

        std::fs::write(repo.path().join(".gitattributes"), "*.psd lockable\n").unwrap();
        assert!(!repos.has_lockable(repo.path()).unwrap(), "rescanned");

        commit_file(repo.path(), ".gitattributes", "*.psd lockable\n");
        assert!(repos.has_lockable(repo.path()).unwrap());
    }

    #[test]
    fn our_locks_are_the_ours_half_of_a_verified_listing_with_owner_and_time() {
        let stdout = br#"{"ours":[{"id":"67673948","path":"a.bin","owner":{"name":"snuedev"},
            "locked_at":"2026-12-17T18:15:00Z"}],"theirs":[{"id":"9","path":"b.bin",
            "owner":{"name":"Key x"},"locked_at":"2026-12-17T18:16:00Z"}]}"#;

        assert_eq!(
            our_locks(stdout).unwrap(),
            [ServerLock {
                id: "67673948".into(),
                path: "a.bin".into(),
                owner: "snuedev".into(),
                locked_at: "2026-12-17T18:15:00Z".into(),
            }]
        );
    }

    #[test]
    fn locksverify_is_read_plain_and_per_remote_as_a_bool() {
        let repo = committed_repo(&[("a.txt", "x")]);
        let at = GitLfsAt {
            repo: repo.path().to_path_buf(),
        };
        assert_eq!(at.verifies().unwrap(), []);
        let set = |key: &str, value: &str| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["config", key, value])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        set("lfs.locksverify", "no");
        set("lfs.https://host/o/r.git/info/lfs.locksverify", "true");

        assert_eq!(
            at.verifies().unwrap(),
            [
                ("lfs.locksverify".to_string(), false),
                (
                    "lfs.https://host/o/r.git/info/lfs.locksverify".to_string(),
                    true
                ),
            ]
        );
    }
}
