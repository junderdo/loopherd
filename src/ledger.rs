//! loopherd's record of the agents it spawned.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::lock::Lock;
use crate::report::{Body, Entry};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub name: String,
    pub pane_id: String,
    /// The agent's `$HERDR_PANE_ID`, kept when a move to another workspace
    /// gave its pane the new id in `pane_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_pane_id: Option<String>,
    /// The pane's shell when the move happened: only its descendants carry
    /// `env_pane_id`, and no restored herdr brings it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_pane_shell: Option<Process>,
    /// The herdr tab holding `pane_id`. Missing in ledgers written before
    /// spawn, revive and restart recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub session_id: Option<String>,
    pub repo: PathBuf,
    pub worktree: Option<PathBuf>,
    /// The worktree's branch at spawn, empty when detached or without a
    /// worktree. Missing in ledgers written before spawn recorded it.
    #[serde(default)]
    pub branch: Option<String>,
    /// Workspace ID at spawn or the last revive; IDs can be reused after a restart.
    pub workspace: String,
    /// Missing in ledgers written before revive existed.
    #[serde(default)]
    pub workspace_label: Option<String>,
    /// Passed to claude at spawn, and again on resume. A lead's are what its
    /// Claude last launched with, sandbox flags included.
    #[serde(default)]
    pub claude_args: Vec<String>,
    pub prompt: Option<String>,
    pub prompt_sent: bool,
    /// RFC 3339, UTC.
    pub created: String,
    /// Finished; revive leaves it alone.
    #[serde(default)]
    pub retired: bool,
    /// RFC 3339, UTC.
    #[serde(default)]
    pub retired_at: Option<String>,
    /// How the run ended (D92). Missing in ledgers written before retire
    /// recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    /// RFC 3339, UTC. Set on a retired entry so `feed` may spawn its name again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<String>,
    /// Set by `loopherd add`; spawn leaves it empty.
    #[serde(default)]
    pub herd: Option<String>,
    /// For a member in no herd, the named shepherd whose pane spawned it,
    /// as `shepherd-<name>`; `None` is the default shepherd's (D336).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shepherd: Option<String>,
    #[serde(default)]
    pub template: Option<String>,
    /// Each param's value by name, for members of a herd.
    #[serde(default)]
    pub params: Option<BTreeMap<String, String>>,
    /// `$HERDR_SOCKET_PATH` at spawn or revive: which herdr the pane is in.
    #[serde(default)]
    pub socket: Option<PathBuf>,
    /// The member's own Claude process, claimed by a hook (LH-71).
    #[serde(default)]
    pub process: Option<Process>,
    /// `None` is a worker.
    #[serde(default)]
    pub role: Option<Role>,
    /// The person whose request started it, else the host's owner person
    /// (D278 item 6). Missing for a member of a host that had no people yet,
    /// and in ledgers written before members recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<StartedBy>,
    /// The label of the machine it runs on; missing is its herd's host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Set on a member of an attended template, whose pane the human sits in (D112).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attended: Option<Attended>,
    /// When an attended member was last restarted or revived, kept here because
    /// its start may never reach its mailbox (D250). RFC 3339, UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarted_at: Option<String>,
    /// Set on a member of a `slot = false` template, which holds no `max` slot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_slot: bool,
    /// Set on a member of a `fold = true` template: `stats` folds its
    /// released lives into the name's next life (D273).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fold: bool,
    /// Why this lead runs without its sandbox, guarded by its tool hook
    /// alone; `None` when sandboxed, and for a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsandboxed: Option<String>,
    /// Why this lead's sandbox can't block Unix sockets, where it started
    /// so under `prefer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sockets_unblocked: Option<String>,
    /// How far `feed` has got with its herd's `after_merge` for this member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_merge: Option<AfterMerge>,
    /// The PRs its `merged` check had named when `after_merge` was last
    /// taken on; empty for a check that names none.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub merged_prs: BTreeSet<u64>,
    /// Where a member started in a clone keeps its sessions: the
    /// `CLAUDE_CONFIG_DIR` its tab was made with, else `~/.claude` (D309).
    /// Missing outside a clone, and in ledgers written before spawn recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_config_dir: Option<PathBuf>,
    /// Earlier runs of this name, oldest first: each retired record that a
    /// new one replaced, kept for `stats`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<AgentRecord>,
    /// Fields another loopherd version wrote, saved back unchanged (D99).
    #[serde(flatten)]
    pub unknown: BTreeMap<String, serde_json::Value>,
}

/// A person as a member records them: the ID is who they are, and the name
/// lets a joined machine, which holds no people, show them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedBy {
    pub person: String,
    pub name: String,
}

/// How a retired run ended (D92).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Feed retired it with its template's `merged` check passing.
    Merged,
    /// Feed retired it without that.
    Closed,
    /// `loopherd release` gave its task back to feed.
    Released,
    /// A plain `loopherd retire`.
    Retired,
    /// Written by another loopherd version; saved back unchanged (D99).
    #[serde(untagged)]
    Unknown(serde_json::Value),
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Merged => "merged",
            Outcome::Closed => "closed",
            Outcome::Released => "released",
            Outcome::Retired => "retired",
            Outcome::Unknown(_) => "-",
        }
    }
}

/// A member's `after_merge`, once a feed has taken it on; it runs again only
/// for a PR not in the member's `merged_prs`.
/// A payload with a field this version lacks loads as `Unknown`, kept whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum AfterMerge {
    /// Taken on by the feed `owner`, which hasn't noted its outcome yet.
    Pending { owner: Process },
    /// Its outcome is in the member's mailbox.
    Noted,
    /// Written by another loopherd version; saved back unchanged (D99).
    #[serde(untagged)]
    Unknown(serde_json::Value),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attended {
    /// The pane `add` ran from, focused again when the member is reaped;
    /// `None` when `add` ran outside herdr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_pane: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Runs its herd's routine loop unattended (D17).
    Lead,
    /// Written by another loopherd version; saved back unchanged (D99).
    #[serde(untagged)]
    Unknown(serde_json::Value),
}

impl AgentRecord {
    /// Whether a process with `$HERDR_PANE_ID` set to `pane` and `lineage`
    /// as itself and its ancestors runs in this member's pane: its agent keeps
    /// the id from before a move to another workspace, and a restored herdr
    /// gives a new shell the current one.
    pub fn is_own_pane(&self, pane: &str, lineage: &[Process]) -> bool {
        self.pane_id == pane
            || (self.env_pane_id.as_deref() == Some(pane)
                && self
                    .env_pane_shell
                    .is_some_and(|shell| lineage.contains(&shell)))
    }

    /// Whether it holds no `max` slot whatever its state: attended, or from
    /// a `slot = false` template. Records from before `no_slot` existed
    /// carry only `attended`.
    pub fn slotless(&self) -> bool {
        self.no_slot || self.attended.is_some()
    }

    pub fn is_lead(&self) -> bool {
        self.role == Some(Role::Lead)
    }

    /// A lead, or a role from another loopherd version that may be one: lead
    /// guards apply to it and feed never reaps it (D99).
    pub fn may_be_lead(&self) -> bool {
        matches!(self.role, Some(Role::Lead | Role::Unknown(_)))
    }

    /// The host it runs on when that isn't `here`, the label of the machine
    /// reading it; `None` for a member of this machine's.
    pub fn hosted_elsewhere(&self, here: Option<&str>) -> Option<&str> {
        self.host.as_deref().filter(|host| Some(*host) != here)
    }

    /// Whether it runs on the herdr whose socket is `here`. A record without a
    /// socket runs on any; one with a socket runs on no herdr whose socket is
    /// unknown. Two spellings of one file, as through a symlink, are one socket.
    pub fn on_herdr(&self, here: Option<&Path>) -> bool {
        let Some(there) = &self.socket else {
            return true;
        };
        here.is_some_and(|here| resolved(here) == resolved(there))
    }
}

/// `entries` without the members hosted elsewhere than `here`, whose panes,
/// paths and processes are another machine's, whatever they match on this one.
pub fn hosted_here(
    mut entries: BTreeMap<String, AgentRecord>,
    here: Option<&str>,
) -> BTreeMap<String, AgentRecord> {
    entries.retain(|_, record| record.hosted_elsewhere(here).is_none());
    entries
}

/// Each host other than `here` with an unretired lead of `herd`, and that
/// lead: its feed reaps the herd's members there, after_merge included, and
/// it alone lands their PRs.
pub fn leads_elsewhere<'a>(
    members: impl IntoIterator<Item = &'a AgentRecord>,
    herd: &str,
    here: Option<&str>,
) -> BTreeMap<&'a str, &'a str> {
    (members.into_iter())
        .filter(|r| !r.retired && r.is_lead() && r.herd.as_deref() == Some(herd))
        .filter_map(|r| Some((r.hosted_elsewhere(here)?, r.name.as_str())))
        .collect()
}

/// `path` with its directory's symlinks resolved; a stopped herdr may have
/// removed its socket file, so the file itself needn't exist.
fn resolved(path: &Path) -> PathBuf {
    let dir = path.parent().and_then(|dir| dir.canonicalize().ok());
    match (dir, path.file_name()) {
        (Some(dir), Some(file)) => dir.join(file),
        _ => path.to_path_buf(),
    }
}

/// A process by PID and start time, so a reused PID isn't mistaken for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub start: u64,
}

pub trait Ledger {
    fn entries(&self) -> Result<BTreeMap<String, AgentRecord>>;
    /// Inserts or replaces the entry for `record.name`. An empty `earlier`
    /// inherits the replaced entry's; a retired entry of a different run
    /// (another `created`) is then appended to it.
    fn record(&mut self, record: AgentRecord) -> Result<()>;
    /// Applies `change` to the current entry for `name`, read fresh under the
    /// ledger lock, so a write made since the caller's `entries` survives.
    /// Saves nothing when `change` fails. Returns the entry as saved.
    fn update(
        &mut self,
        name: &str,
        change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
    ) -> Result<AgentRecord>;
    /// Removes every run of `herd`, current or in an entry's `earlier`, read
    /// fresh under the ledger lock; refuses, removing nothing, while any
    /// entry of `herd` is not retired. An entry left with other runs keeps
    /// them, the newest becoming the entry. Runs `before` with the names
    /// left with no run while holding the lock, and saves nothing when it
    /// fails.
    fn remove_herd(
        &mut self,
        herd: &str,
        before: &mut dyn FnMut(&[String]) -> Result<()>,
    ) -> Result<RemovedHerd>;
    /// Makes every run of `old`, current or in an entry's `earlier`, `new`'s,
    /// read fresh under the ledger lock, and renames `lead`'s entry, its
    /// earlier runs with it, from its first name to its second. Refuses,
    /// changing nothing, while any entry of `old` is not retired, or when
    /// `new` has a run, unless `resumed`, when those are the renamed herd's,
    /// or the lead's new name an entry. Runs `before` while holding the lock,
    /// once nothing refuses, and saves nothing when it fails. Returns how
    /// many entries hold a run renamed.
    fn rename_herd(
        &mut self,
        old: &str,
        _new: &str,
        _lead: Option<(&str, &str)>,
        _resumed: bool,
        _before: &mut dyn FnMut() -> Result<()>,
    ) -> Result<usize> {
        anyhow::bail!("this ledger can't rename {old}")
    }
    /// Removes `name`'s entry and its earlier runs; one not there is already removed.
    fn remove(&mut self, name: &str) -> Result<()> {
        anyhow::bail!("this ledger can't remove {name}")
    }
    /// Appends a `start` boundary to `name`'s mailbox in `mailboxes`; `resumed` when the
    /// conversation carried over, as on a revive. A warning when the start is
    /// recorded but an awaiting mark naming `name` couldn't be cleared.
    fn started(
        &mut self,
        mailboxes: &dyn crate::report::Mailboxes,
        name: &str,
        at: SystemTime,
        resumed: bool,
    ) -> Result<Option<String>>;
    /// Whether this process is refused writing the ledger, as one in a
    /// lead's sandbox is (D97). Takes no lock.
    fn read_only(&self) -> Result<bool> {
        Ok(false)
    }
    /// The directory whose permissions decide [`Ledger::read_only`].
    fn dir_shown(&self) -> Option<PathBuf> {
        None
    }
    /// The host label of the machine whose members these are: a record
    /// naming another host is that host's to act on.
    fn host(&self) -> Option<&str> {
        None
    }
    /// This machine's own records that [`Ledger::entries`] leaves out, which
    /// a listing mustn't take for strays.
    fn left_out(&self) -> Result<Vec<AgentRecord>> {
        Ok(vec![])
    }
    /// Whether this machine hosts members of another machine's herds, whose
    /// stores the authority keeps there.
    fn joined(&self) -> bool {
        false
    }
    /// The host whose member holds `name`, retired or not, on a joined
    /// machine, even while this machine's own record of it is the one shown.
    fn held_elsewhere(&self, _name: &str) -> Option<&str> {
        None
    }
    /// Fails when `name` had a run in a private herd and `herd`, the next
    /// one's, is followed, or the other way round. A name's record and
    /// mailbox carry on from run to run, so the authority would get a private
    /// herd's, or lose the followed one's (D508).
    fn refuse_mixed_runs(&self, _name: &str, _herd: Option<&str>) -> Result<()> {
        Ok(())
    }
}

/// The ledger entries `remove_herd` changed, by name.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RemovedHerd {
    /// Entries removed: every run was the herd's.
    pub gone: Vec<String>,
    /// Entries that lost the herd's runs and kept others.
    pub trimmed: Vec<String>,
}

/// The entries holding a run of `herd`, split by whether removing those runs
/// leaves any.
pub fn herd_runs(entries: &BTreeMap<String, AgentRecord>, herd: &str) -> RemovedHerd {
    let mut runs = RemovedHerd::default();
    for (name, record) in entries {
        match without_herd(record.clone(), herd) {
            None => runs.gone.push(name.clone()),
            Some(left) if left != *record => runs.trimmed.push(name.clone()),
            Some(_) => {}
        }
    }
    runs
}

/// `record`'s runs not of `herd`: the newest as the entry, the rest as its
/// `earlier`, oldest first. `None` when every run was `herd`'s.
fn without_herd(mut record: AgentRecord, herd: &str) -> Option<AgentRecord> {
    let mut runs = std::mem::take(&mut record.earlier);
    runs.push(record);
    runs.retain(|r| r.herd.as_deref() != Some(herd));
    let mut newest = runs.pop()?;
    newest.earlier = runs;
    Some(newest)
}

fn insert(entries: &mut BTreeMap<String, AgentRecord>, mut record: AgentRecord) {
    if let Some(mut old) = entries.remove(&record.name) {
        let kept = std::mem::take(&mut old.earlier);
        if record.earlier.is_empty() {
            record.earlier = kept;
        }
        if old.retired && old.created != record.created {
            record.earlier.push(old);
        }
    }
    entries.insert(record.name.clone(), record);
}

/// The names of `herd`'s entries that are not retired.
fn live_in_herd(entries: &BTreeMap<String, AgentRecord>, herd: &str) -> Vec<String> {
    in_herd(entries, herd)
        .filter(|r| !r.retired)
        .map(|r| r.name.clone())
        .collect()
}

fn in_herd<'a>(
    entries: &'a BTreeMap<String, AgentRecord>,
    herd: &'a str,
) -> impl Iterator<Item = &'a AgentRecord> {
    entries
        .values()
        .filter(move |r| r.herd.as_deref() == Some(herd))
}

fn remove_herd_from(
    entries: &mut BTreeMap<String, AgentRecord>,
    herd: &str,
    before: &mut dyn FnMut(&[String]) -> Result<()>,
) -> Result<RemovedHerd> {
    let live = live_in_herd(entries, herd);
    if !live.is_empty() {
        anyhow::bail!("not retired: {}", live.join(", "));
    }
    let removed = herd_runs(entries, herd);
    before(&removed.gone)?;
    for name in &removed.gone {
        entries.remove(name);
    }
    for name in &removed.trimmed {
        let record = entries.remove(name).expect("trimmed entry exists");
        entries.extend(without_herd(record, herd).map(|r| (name.clone(), r)));
    }
    Ok(removed)
}

fn rename_herd_in(
    entries: &mut BTreeMap<String, AgentRecord>,
    old: &str,
    new: &str,
    lead: Option<(&str, &str)>,
    resumed: bool,
    before: &mut dyn FnMut() -> Result<()>,
) -> Result<usize> {
    let live = live_in_herd(entries, old);
    if !live.is_empty() {
        anyhow::bail!("refused: not retired: {}", live.join(", "));
    }
    let taken = herd_runs(entries, new);
    if !resumed && let Some(name) = taken.gone.iter().chain(&taken.trimmed).next() {
        anyhow::bail!(
            "refused: {name} still holds a run of an earlier herd {new}; loopherd herd remove {new} clears it"
        );
    }
    let lead = lead.filter(|(from, _)| entries.contains_key(*from));
    if let Some((_, to)) = lead
        && entries.contains_key(to)
    {
        anyhow::bail!("refused: {to} is already in the ledger");
    }
    before()?;
    let mut held = 0;
    for record in entries.values_mut() {
        let mut renamed = false;
        for run in
            std::iter::once(&mut record.herd).chain(record.earlier.iter_mut().map(|r| &mut r.herd))
        {
            if run.as_deref() == Some(old) {
                *run = Some(new.into());
                renamed = true;
            }
        }
        held += usize::from(renamed);
    }
    if let Some((from, to)) = lead {
        let mut record = entries.remove(from).expect("the lead's entry exists");
        for run in
            std::iter::once(&mut record.name).chain(record.earlier.iter_mut().map(|r| &mut r.name))
        {
            *run = to.into();
        }
        entries.insert(to.into(), record);
    }
    Ok(held)
}

/// `name` had a run in `herd`, on the other side of a private herd and a
/// followed one than the run asked for ([`Ledger::refuse_mixed_runs`]). Its
/// text may name a private herd, so no answer to a request holds it.
#[derive(Debug)]
pub struct MixedRuns {
    name: String,
    herd: Option<String>,
}

impl std::fmt::Display for MixedRuns {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let whose = match &self.herd {
            Some(herd) => format!("herd {herd}'s"),
            None => "in no herd".into(),
        };
        write!(
            f,
            "{} was {whose} on this machine, and a private and a followed herd can't share a \
             member's record and reports; pick another name",
            self.name
        )
    }
}

impl std::error::Error for MixedRuns {}

/// A JSON file of entries keyed by agent name.
#[derive(Clone)]
pub struct FileLedger {
    path: PathBuf,
    host: Option<String>,
    /// Other hosts' members, read-only, on a machine hosting members of an
    /// authority's herds; `None` where this machine hosts its herds itself.
    others: Option<Arc<BTreeMap<String, AgentRecord>>>,
    /// Which of this machine's own records [`Ledger::entries`] gives, every one when `None`.
    only: Option<Only>,
    /// Which herds are private, on a machine that joined an authority.
    place: Option<crate::joined::Place>,
}

/// Some of the records in the ledger of a machine that joined an authority (D508).
#[derive(Debug, Clone)]
pub enum Only {
    /// Private herds' members and those in no herd.
    Private(crate::joined::Place),
    /// Followed herds' members.
    Followed(crate::joined::Place),
}

impl Only {
    fn gives(&self, record: &AgentRecord) -> bool {
        match self {
            Only::Private(place) => place.is_private_member(record),
            Only::Followed(place) => !place.is_private_member(record),
        }
    }
}

impl FileLedger {
    #[cfg(test)]
    pub fn new(path: PathBuf) -> Self {
        FileLedger::hosted(path, None)
    }

    /// The ledger at `path` of the machine labelled `host`.
    pub fn hosted(path: PathBuf, host: Option<String>) -> Self {
        FileLedger {
            path,
            host,
            others: None,
            only: None,
            place: None,
        }
    }

    /// The ledger at `path` of `host`'s own members, beside `others`, the
    /// authority's records of every member: those hosted elsewhere are read
    /// and never written, and a record written here is stamped `host`'s.
    pub fn beside(path: PathBuf, host: String, others: BTreeMap<String, AgentRecord>) -> Self {
        let here = Some(host.as_str());
        let others = others
            .into_iter()
            .filter(|(_, r)| r.hosted_elsewhere(here).is_some())
            .collect();
        FileLedger {
            path,
            host: Some(host),
            others: Some(Arc::new(others)),
            only: None,
            place: None,
        }
    }

    /// This ledger on a machine that joined an authority, `place` telling its private herds.
    pub fn joined_at(&self, place: crate::joined::Place) -> Self {
        FileLedger {
            place: Some(place),
            ..self.clone()
        }
    }

    fn refuse_mixed(
        &self,
        entries: &BTreeMap<String, AgentRecord>,
        name: &str,
        herd: Option<&str>,
    ) -> Result<()> {
        let place = self.place.as_ref().filter(|p| p.knows_its_authority());
        let (Some(place), Some(held)) = (place, entries.get(name)) else {
            return Ok(());
        };
        let private = |herd: Option<&str>| herd.is_none_or(|herd| place.is_private(herd));
        let mut runs = held.earlier.iter().chain([held]);
        let Some(run) = runs.find(|r| private(r.herd.as_deref()) != private(herd)) else {
            return Ok(());
        };
        Err(MixedRuns {
            name: name.into(),
            herd: run.herd.clone(),
        }
        .into())
    }

    /// This ledger giving only `only` of this machine's own records. Writes still reach every one.
    pub fn only(&self, only: Only) -> Self {
        FileLedger {
            only: Some(only),
            ..self.clone()
        }
    }

    /// Fails while another host's member holds `name`, retired or not: the
    /// authority's stores for it continue that member's history.
    fn refuse_others(&self, name: &str) -> Result<()> {
        match self.held_elsewhere(name) {
            Some(host) => anyhow::bail!("{name} runs on {host}; run it there"),
            None => Ok(()),
        }
    }

    /// This ledger showing only this machine's own members, even one whose
    /// name another host reused.
    pub fn own(&self) -> Self {
        FileLedger {
            others: self.others.as_ref().map(|_| Arc::default()),
            ..self.clone()
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// loopherd's state dir, which holds the ledger.
    pub fn dir(&self) -> Result<PathBuf> {
        Ok(self
            .path
            .parent()
            .context("ledger path has no parent")?
            .to_path_buf())
    }

    /// Whether the ledger lock, or the nearest folder above it that exists,
    /// may be written. Creates nothing, so a dry run leaves no trace.
    fn writable(&self) -> Result<bool> {
        let lock = self.path.with_extension("lock");
        let probe = lock
            .ancestors()
            .find(|p| p.exists())
            .context("ledger path has no existing parent")?;
        let e = if probe == lock {
            // A real open: macOS's sandbox denies writes that access(2) may still allow.
            match fs::OpenOptions::new().write(true).open(&lock) {
                Ok(_) => return Ok(true),
                Err(e) => e,
            }
        } else {
            match crate::platform::can_write(probe) {
                Ok(()) => return Ok(true),
                Err(e) => e,
            }
        };
        match e.kind() {
            io::ErrorKind::ReadOnlyFilesystem | io::ErrorKind::PermissionDenied => Ok(false),
            _ => Err(e).with_context(|| format!("check {}", probe.display())),
        }
    }

    /// Held by every writer for its read-modify-write; readers see whole
    /// files, since `save` renames into place.
    fn lock(&self) -> Result<Lock> {
        let dir = self.path.parent().context("ledger path has no parent")?;
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let path = self.path.with_extension("lock");
        let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }

    fn load(&self) -> Result<BTreeMap<String, AgentRecord>> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse ledger {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e).with_context(|| format!("read ledger {}", self.path.display())),
        }
    }

    fn save(&self, entries: &BTreeMap<String, AgentRecord>) -> Result<()> {
        let dir = self.path.parent().context("ledger path has no parent")?;
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let tmp = temp_path(&self.path);
        let mut file = fs::File::create(&tmp)?;
        serde_json::to_writer_pretty(&mut file, entries)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("replace ledger {}", self.path.display()))
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    path.with_file_name(name)
}

impl Ledger for FileLedger {
    fn read_only(&self) -> Result<bool> {
        Ok(!self.writable()?)
    }

    fn dir_shown(&self) -> Option<PathBuf> {
        self.dir().ok()
    }

    fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    fn left_out(&self) -> Result<Vec<AgentRecord>> {
        let Some(only) = &self.only else {
            return Ok(vec![]);
        };
        Ok(self
            .load()?
            .into_values()
            .filter(|r| !only.gives(r))
            .collect())
    }

    fn joined(&self) -> bool {
        self.others.is_some()
    }

    fn held_elsewhere(&self, name: &str) -> Option<&str> {
        self.others.as_ref()?.get(name)?.host.as_deref()
    }

    fn refuse_mixed_runs(&self, name: &str, herd: Option<&str>) -> Result<()> {
        match self.place {
            Some(_) => self.refuse_mixed(&self.load()?, name, herd),
            None => Ok(()),
        }
    }

    /// Another host's record shows over this machine's retired one of the
    /// same name: that host reused the name since.
    fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
        let mut entries = self.others.as_deref().cloned().unwrap_or_default();
        let given = |r: &AgentRecord| self.only.as_ref().is_none_or(|only| only.gives(r));
        for (name, own) in self.load()?.into_iter().filter(|(_, r)| given(r)) {
            if !own.retired || !entries.contains_key(&name) {
                entries.insert(name, own);
            }
        }
        Ok(entries)
    }

    fn record(&mut self, mut record: AgentRecord) -> Result<()> {
        self.refuse_others(&record.name)?;
        if self.others.is_some() && record.host.is_none() {
            record.host = self.host.clone();
        }
        let _lock = self.lock()?;
        let mut entries = self.load()?;
        self.refuse_mixed(&entries, &record.name, record.herd.as_deref())?;
        insert(&mut entries, record);
        self.save(&entries)
    }

    fn update(
        &mut self,
        name: &str,
        change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
    ) -> Result<AgentRecord> {
        self.refuse_others(name)?;
        let _lock = self.lock()?;
        let mut entries = self.load()?;
        let record = entries
            .get_mut(name)
            .ok_or_else(|| anyhow::anyhow!("{name} is not in the ledger"))?;
        change(record)?;
        let saved = record.clone();
        self.save(&entries)?;
        Ok(saved)
    }

    fn remove_herd(
        &mut self,
        herd: &str,
        before: &mut dyn FnMut(&[String]) -> Result<()>,
    ) -> Result<RemovedHerd> {
        let _lock = self.lock()?;
        let mut entries = self.load()?;
        let removed = remove_herd_from(&mut entries, herd, before)?;
        if removed != RemovedHerd::default() {
            self.save(&entries)?;
        }
        Ok(removed)
    }

    fn rename_herd(
        &mut self,
        old: &str,
        new: &str,
        lead: Option<(&str, &str)>,
        resumed: bool,
        before: &mut dyn FnMut() -> Result<()>,
    ) -> Result<usize> {
        let _lock = self.lock()?;
        let mut entries = self.load()?;
        let held = rename_herd_in(&mut entries, old, new, lead, resumed, before)?;
        if held > 0 {
            self.save(&entries)?;
        }
        Ok(held)
    }

    fn remove(&mut self, name: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut entries = self.load()?;
        if entries.remove(name).is_some() {
            self.save(&entries)?;
        }
        Ok(())
    }

    fn started(
        &mut self,
        mailboxes: &dyn crate::report::Mailboxes,
        name: &str,
        at: SystemTime,
        resumed: bool,
    ) -> Result<Option<String>> {
        mailboxes.append(name, &Entry::new(at, Body::Start { resumed }))?;
        Ok(crate::awaiting::started(mailboxes, name)
            .map(|e| format!("its awaiting marks weren't all cleared: {e}")))
    }
}

/// Entries, and the names `started` was called with, in order.
#[cfg(test)]
#[derive(Default, Clone)]
pub struct MemLedger(pub BTreeMap<String, AgentRecord>, pub Vec<String>);

#[cfg(test)]
impl Ledger for MemLedger {
    fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
        Ok(self.0.clone())
    }

    fn record(&mut self, record: AgentRecord) -> Result<()> {
        insert(&mut self.0, record);
        Ok(())
    }

    fn update(
        &mut self,
        name: &str,
        change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
    ) -> Result<AgentRecord> {
        let record = self
            .0
            .get_mut(name)
            .ok_or_else(|| anyhow::anyhow!("{name} is not in the ledger"))?;
        change(record)?;
        Ok(record.clone())
    }

    fn remove_herd(
        &mut self,
        herd: &str,
        before: &mut dyn FnMut(&[String]) -> Result<()>,
    ) -> Result<RemovedHerd> {
        remove_herd_from(&mut self.0, herd, before)
    }

    fn rename_herd(
        &mut self,
        old: &str,
        new: &str,
        lead: Option<(&str, &str)>,
        resumed: bool,
        before: &mut dyn FnMut() -> Result<()>,
    ) -> Result<usize> {
        rename_herd_in(&mut self.0, old, new, lead, resumed, before)
    }

    fn remove(&mut self, name: &str) -> Result<()> {
        self.0.remove(name);
        Ok(())
    }

    fn started(
        &mut self,
        _: &dyn crate::report::Mailboxes,
        name: &str,
        _at: SystemTime,
        _resumed: bool,
    ) -> Result<Option<String>> {
        self.1.push(name.into());
        Ok(None)
    }
}

/// A [`MemLedger`] whose mailbox can't be written.
#[cfg(test)]
#[derive(Default)]
pub struct NoMailbox(pub MemLedger);

#[cfg(test)]
impl Ledger for NoMailbox {
    fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
        self.0.entries()
    }

    fn record(&mut self, record: AgentRecord) -> Result<()> {
        self.0.record(record)
    }

    fn update(
        &mut self,
        name: &str,
        change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
    ) -> Result<AgentRecord> {
        self.0.update(name, change)
    }

    fn remove_herd(
        &mut self,
        herd: &str,
        before: &mut dyn FnMut(&[String]) -> Result<()>,
    ) -> Result<RemovedHerd> {
        self.0.remove_herd(herd, before)
    }

    fn started(
        &mut self,
        _: &dyn crate::report::Mailboxes,
        _: &str,
        _: SystemTime,
        _resumed: bool,
    ) -> Result<Option<String>> {
        anyhow::bail!("disk full")
    }
}

/// A [`MemLedger`] whose entries can't be updated.
#[cfg(test)]
pub struct NoUpdate(pub MemLedger);

#[cfg(test)]
impl Ledger for NoUpdate {
    fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
        self.0.entries()
    }

    fn record(&mut self, record: AgentRecord) -> Result<()> {
        self.0.record(record)
    }

    fn update(
        &mut self,
        _: &str,
        _: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
    ) -> Result<AgentRecord> {
        anyhow::bail!("disk full")
    }

    fn remove_herd(
        &mut self,
        herd: &str,
        before: &mut dyn FnMut(&[String]) -> Result<()>,
    ) -> Result<RemovedHerd> {
        self.0.remove_herd(herd, before)
    }

    fn started(
        &mut self,
        mailboxes: &dyn crate::report::Mailboxes,
        name: &str,
        at: SystemTime,
        resumed: bool,
    ) -> Result<Option<String>> {
        self.0.started(mailboxes, name, at, resumed)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::report::{self, FileMailboxes, Mailboxes};

    fn record(name: &str, prompt_sent: bool) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w1:p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some("abc".into()),
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: Some("loopherd".into()),
            claude_args: vec!["--model".into(), "opus".into()],
            prompt: Some("go".into()),
            prompt_sent,
            created: "2026-10-31T00:00:00Z".into(),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: None,
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role: None,
            attended: None,
            restarted_at: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    #[test]
    fn a_ledger_without_the_process_field_parses() {
        let mut json = serde_json::to_value(record("a", true)).unwrap();
        json.as_object_mut().unwrap().remove("process");
        let parsed: AgentRecord = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.process, None);
    }

    #[test]
    fn a_ledger_beside_other_hosts_reads_their_members_and_writes_only_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let hosted = |name: &str, host: &str| AgentRecord {
            host: Some(host.into()),
            ..record(name, true)
        };
        let others = BTreeMap::from([
            ("d".to_string(), hosted("d", "desk")),
            ("l".to_string(), hosted("l", "laptop")),
        ]);
        let path = dir.path().join("ledger.json");
        let mut ledger = FileLedger::beside(path.clone(), "laptop".into(), others);

        ledger.record(record("a", false)).unwrap();
        let refused = ledger.record(record("d", false)).unwrap_err();
        let unchanged = ledger.update("d", &mut |_| Ok(())).unwrap_err();

        assert_eq!(format!("{refused:#}"), "d runs on desk; run it there");
        assert_eq!(format!("{unchanged:#}"), "d runs on desk; run it there");
        let entries = ledger.entries().unwrap();
        assert_eq!(entries.keys().collect::<Vec<_>>(), ["a", "d"]);
        assert_eq!(entries["a"].host.as_deref(), Some("laptop"));
        let own = FileLedger::new(path).entries().unwrap();
        assert_eq!(own.keys().collect::<Vec<_>>(), ["a"]);
    }

    #[test]
    fn a_name_another_host_retired_still_holds_on_a_joined_machine() {
        let dir = tempfile::tempdir().unwrap();
        let retired = AgentRecord {
            host: Some("desk".into()),
            retired: true,
            ..record("d", true)
        };
        let others = BTreeMap::from([("d".to_string(), retired)]);
        let mut ledger =
            FileLedger::beside(dir.path().join("ledger.json"), "laptop".into(), others);

        let refused = ledger.record(record("d", false)).unwrap_err();

        assert_eq!(format!("{refused:#}"), "d runs on desk; run it there");
        assert!(ledger.joined());
        assert!(!FileLedger::new(dir.path().join("own.json")).joined());
    }

    #[test]
    fn another_hosts_record_shows_over_this_machines_retired_one_but_not_its_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut own = FileLedger::hosted(path.clone(), Some("laptop".into()));
        for (name, retired) in [("old", true), ("live", false)] {
            own.record(AgentRecord {
                host: Some("laptop".into()),
                retired,
                ..record(name, true)
            })
            .unwrap();
        }
        let on_desk = |name: &str| AgentRecord {
            host: Some("desk".into()),
            ..record(name, true)
        };
        let others = ["old", "live"].map(|name| (name.to_string(), on_desk(name)));
        let ledger = FileLedger::beside(path, "laptop".into(), others.into());

        let entries = ledger.entries().unwrap();

        assert_eq!(entries["old"].host.as_deref(), Some("desk"));
        assert_eq!(entries["live"].host.as_deref(), Some("laptop"));
        for name in ["old", "live"] {
            let err = crate::spawn::ensure_name_here(&ledger, name).unwrap_err();
            assert!(format!("{err:#}").contains("runs on desk"), "{err:#}");
        }
    }

    #[test]
    fn file_ledger_keeps_entries_by_name_across_instances() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/ledger.json");
        let mut ledger = FileLedger::new(path.clone());
        ledger.record(record("a", false)).unwrap();
        ledger.record(record("b", false)).unwrap();
        ledger.record(record("a", true)).unwrap();

        let entries = FileLedger::new(path).load().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["a"], record("a", true));
        assert_eq!(entries["b"], record("b", false));
    }

    #[test]
    fn recording_over_a_released_entry_keeps_it_as_an_earlier_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("ledger.json"));
        let first = AgentRecord {
            retired: true,
            released_at: Some("2026-11-02T00:00:00Z".into()),
            ..record("a", true)
        };
        ledger.record(first.clone()).unwrap();
        let second = AgentRecord {
            retired: true,
            released_at: Some("2026-11-04T00:00:00Z".into()),
            created: "2026-11-03T00:00:00Z".into(),
            ..record("a", true)
        };
        ledger.record(second.clone()).unwrap();

        ledger.record(record("a", false)).unwrap();

        let entry = &ledger.entries().unwrap()["a"];
        assert_eq!(entry.earlier, [first, second]);
        assert!(!entry.retired);
    }

    #[test]
    fn recording_over_an_unreleased_entry_replaces_it_and_keeps_its_earlier_runs() {
        let mut ledger = MemLedger::default();
        let earlier = AgentRecord {
            retired: true,
            released_at: Some("2026-11-02T00:00:00Z".into()),
            ..record("a", true)
        };
        ledger.record(earlier.clone()).unwrap();
        let current = AgentRecord {
            created: "2026-11-03T00:00:00Z".into(),
            ..record("a", false)
        };
        ledger.record(current.clone()).unwrap();

        ledger
            .record(AgentRecord {
                prompt_sent: true,
                ..current
            })
            .unwrap();

        let entry = &ledger.entries().unwrap()["a"];
        assert_eq!(entry.earlier, [earlier]);
        assert!(entry.prompt_sent);
    }

    fn released(name: &str, created: &str) -> AgentRecord {
        AgentRecord {
            retired: true,
            created: created.into(),
            released_at: Some("2026-11-10T00:00:00Z".into()),
            ..record(name, true)
        }
    }

    #[test]
    fn recording_a_new_run_over_a_retired_unreleased_entry_keeps_it_as_an_earlier_run() {
        let mut ledger = MemLedger::default();
        let retired = AgentRecord {
            retired: true,
            retired_at: Some("2026-11-02T00:00:00Z".into()),
            outcome: None,
            ..record("a", true)
        };
        ledger.record(retired.clone()).unwrap();

        ledger
            .record(AgentRecord {
                created: "2026-11-03T00:00:00Z".into(),
                ..record("a", false)
            })
            .unwrap();

        let entry = &ledger.entries().unwrap()["a"];
        assert_eq!(entry.earlier, [retired]);
        assert_eq!(entry.created, "2026-11-03T00:00:00Z");
    }

    #[test]
    fn re_recording_a_retired_entry_of_the_same_run_keeps_no_copy_of_it() {
        let mut ledger = MemLedger::default();
        let retired = AgentRecord {
            retired: true,
            ..record("a", true)
        };
        ledger.record(retired.clone()).unwrap();

        ledger.record(record("a", true)).unwrap();

        assert_eq!(ledger.entries().unwrap()["a"].earlier, []);
    }

    #[test]
    fn re_recording_a_released_entry_as_it_is_keeps_no_copy_of_it() {
        let mut ledger = MemLedger::default();
        let entry = released("a", "2026-11-01T00:00:00Z");
        ledger.record(entry.clone()).unwrap();

        ledger.record(entry.clone()).unwrap();

        assert_eq!(ledger.entries().unwrap()["a"], entry);
    }

    #[test]
    fn a_new_run_with_its_own_earlier_list_still_gets_the_released_one_appended() {
        let mut ledger = MemLedger::default();
        let oldest = released("a", "2026-11-01T00:00:00Z");
        let replaced = released("a", "2026-11-03T00:00:00Z");
        ledger.record(replaced.clone()).unwrap();

        ledger
            .record(AgentRecord {
                claude_config_dir: None,
                earlier: vec![oldest.clone()],
                ..record("a", false)
            })
            .unwrap();

        assert_eq!(ledger.entries().unwrap()["a"].earlier, [oldest, replaced]);
    }

    #[test]
    fn file_ledger_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("ledger.json"));
        ledger.record(record("a", true)).unwrap();
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, vec!["ledger.json", "ledger.lock"]);
    }

    #[test]
    fn update_changes_the_current_entry_and_keeps_a_write_made_since_the_caller_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut hook = FileLedger::new(path.clone());
        let mut retire = FileLedger::new(path);
        hook.record(record("a", true)).unwrap();
        let stale = hook.entries().unwrap()["a"].clone();

        retire
            .update("a", &mut |r| {
                r.retired = true;
                Ok(())
            })
            .unwrap();
        let saved = hook
            .update("a", &mut |r| {
                r.session_id = Some("new".into());
                Ok(())
            })
            .unwrap();

        assert!(!stale.retired);
        assert!(saved.retired);
        let now = hook.entries().unwrap()["a"].clone();
        assert!(now.retired);
        assert_eq!(now.session_id.as_deref(), Some("new"));
    }

    #[test]
    fn update_saves_nothing_when_the_change_fails_or_the_entry_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("ledger.json"));
        ledger.record(record("a", true)).unwrap();
        let failed = ledger.update("a", &mut |r| {
            r.retired = true;
            anyhow::bail!("no")
        });
        assert!(failed.is_err());
        assert!(!ledger.entries().unwrap()["a"].retired);
        assert!(ledger.update("zz", &mut |_| Ok(())).is_err());
    }

    fn member(name: &str, herd: &str, retired: bool) -> AgentRecord {
        AgentRecord {
            herd: Some(herd.into()),
            retired,
            ..record(name, true)
        }
    }

    #[test]
    fn remove_herd_removes_its_entries_and_keeps_a_write_made_since_the_caller_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut remover = FileLedger::new(path.clone());
        let mut other = FileLedger::new(path);
        remover.record(member("a", "old", true)).unwrap();
        remover.record(member("b", "old", true)).unwrap();
        remover.record(member("c", "live", false)).unwrap();
        let _stale = remover.entries().unwrap();

        other.record(member("d", "live", false)).unwrap();
        let mut seen = vec![];
        let removed = remover
            .remove_herd("old", &mut |names| {
                seen = names.to_vec();
                Ok(())
            })
            .unwrap();

        assert_eq!(removed.gone, ["a", "b"]);
        assert!(removed.trimmed.is_empty());
        assert_eq!(seen, ["a", "b"]);
        let left: Vec<_> = remover.entries().unwrap().into_keys().collect();
        assert_eq!(left, ["c", "d"]);
    }

    #[test]
    fn remove_herd_saves_an_entry_that_only_lost_an_earlier_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("ledger.json"));
        ledger.record(member("a", "old", true)).unwrap();
        ledger
            .record(AgentRecord {
                created: "later".into(),
                ..member("a", "live", false)
            })
            .unwrap();
        assert_eq!(ledger.entries().unwrap()["a"].earlier.len(), 1);

        let removed = ledger.remove_herd("old", &mut |_| Ok(())).unwrap();

        assert_eq!(removed.trimmed, ["a"]);
        let a = &ledger.entries().unwrap()["a"];
        assert_eq!((a.herd.as_deref(), a.earlier.len()), (Some("live"), 0));
    }

    #[test]
    fn remove_herd_removes_nothing_while_one_of_its_entries_is_not_retired() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("ledger.json"));
        ledger.record(member("a", "old", true)).unwrap();
        ledger.record(member("b", "old", false)).unwrap();
        let mut called = false;

        let err = ledger
            .remove_herd("old", &mut |_| {
                called = true;
                Ok(())
            })
            .unwrap_err();

        assert_eq!(format!("{err:#}"), "not retired: b");
        assert!(!called);
        assert_eq!(ledger.entries().unwrap().len(), 2);
    }

    #[test]
    fn remove_herd_removes_nothing_when_its_before_step_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("ledger.json"));
        ledger.record(member("a", "old", true)).unwrap();

        let err = ledger
            .remove_herd("old", &mut |_| anyhow::bail!("disk full"))
            .unwrap_err();

        assert_eq!(format!("{err:#}"), "disk full");
        assert_eq!(ledger.entries().unwrap().len(), 1);
    }

    #[test]
    fn writers_in_parallel_all_land() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    FileLedger::new(path)
                        .record(record(&format!("m{i}"), true))
                        .unwrap();
                })
            })
            .collect();
        writers.into_iter().for_each(|w| w.join().unwrap());
        assert_eq!(FileLedger::new(path).entries().unwrap().len(), 8);
    }

    #[test]
    fn a_ledger_written_before_retire_and_revive_loads_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        fs::write(
            &path,
            r#"{"lh-8": {"name": "lh-8", "pane_id": "w1:p1", "session_id": "abc",
                "repo": "/src/repo", "worktree": null, "workspace": "w1",
                "prompt": null, "prompt_sent": true, "created": "2026-10-31T00:00:00Z"}}"#,
        )
        .unwrap();
        let entries = FileLedger::new(path).entries().unwrap();
        let entry = &entries["lh-8"];
        assert!(!entry.retired);
        assert_eq!(entry.retired_at, None);
        assert_eq!(entry.workspace_label, None);
        assert!(entry.claude_args.is_empty());
        assert_eq!(entry.herd, None);
        assert_eq!(entry.template, None);
        assert_eq!(entry.params, None);
        assert_eq!(entry.branch, None);
        assert_eq!(entry.socket, None);
        assert_eq!(entry.role, None);
    }

    #[test]
    fn a_lead_role_survives_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let lead = AgentRecord {
            role: Some(Role::Lead),
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            ..record("lead-h", true)
        };
        FileLedger::new(path.clone()).record(lead).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("\"role\": \"lead\"")
        );
        let entries = FileLedger::new(path).entries().unwrap();
        assert_eq!(entries["lead-h"].role, Some(Role::Lead));
    }

    fn ledger_from_a_newer_version(dir: &Path) -> PathBuf {
        let path = dir.join("ledger.json");
        fs::write(
            &path,
            r#"{"lh-9": {"name": "lh-9", "pane_id": "w1:p1", "session_id": "abc",
                "repo": "/src/repo", "worktree": null, "workspace": "w1",
                "prompt": null, "prompt_sent": true, "created": "2026-10-31T00:00:00Z",
                "retired": true, "outcome": "abandoned", "role": "reviewer",
                "after_merge": {"failed": {"code": 2}}, "colour": "blue",
                "earlier": [{"name": "lh-9", "pane_id": "w1:p0", "session_id": null,
                    "repo": "/src/repo", "worktree": null, "workspace": "w1",
                    "prompt": null, "prompt_sent": true,
                    "created": "2026-10-30T00:00:00Z", "after_merge": "skipped",
                    "shade": 3}]}}"#,
        )
        .unwrap();
        path
    }

    #[test]
    fn unknown_variants_load_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let entries = FileLedger::new(ledger_from_a_newer_version(dir.path()))
            .entries()
            .unwrap();
        let entry = &entries["lh-9"];
        assert_eq!(entry.outcome, Some(Outcome::Unknown("abandoned".into())));
        assert_eq!(entry.role, Some(Role::Unknown("reviewer".into())));
        assert_eq!(
            entry.after_merge,
            Some(AfterMerge::Unknown(
                serde_json::json!({"failed": {"code": 2}})
            ))
        );
        assert_eq!(
            entry.earlier[0].after_merge,
            Some(AfterMerge::Unknown("skipped".into()))
        );
        assert!(!entry.is_lead());
    }

    #[test]
    fn a_pending_after_merge_with_a_field_this_version_lacks_loads_as_unknown() {
        let pending =
            serde_json::json!({"pending": {"owner": {"pid": 7, "start": 1}, "since": "x"}});
        let mut json = serde_json::to_value(record("a", true)).unwrap();
        json["after_merge"] = pending.clone();
        let parsed: AgentRecord = serde_json::from_value(json).unwrap();
        assert_eq!(
            parsed.after_merge,
            Some(AfterMerge::Unknown(pending.clone()))
        );
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()["after_merge"],
            pending
        );
    }

    #[test]
    fn unknown_fields_and_variants_survive_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_from_a_newer_version(dir.path());
        FileLedger::new(path.clone())
            .update("lh-9", &mut |r| {
                r.released_at = Some("2026-11-01T00:00:00Z".into());
                Ok(())
            })
            .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let entry = &saved["lh-9"];
        assert_eq!(entry["released_at"], "2026-11-01T00:00:00Z");
        assert_eq!(entry["colour"], "blue");
        assert_eq!(entry["outcome"], "abandoned");
        assert_eq!(entry["role"], "reviewer");
        assert_eq!(
            entry["after_merge"],
            serde_json::json!({"failed": {"code": 2}})
        );
        assert_eq!(entry["earlier"][0]["shade"], 3);
        assert_eq!(entry["earlier"][0]["after_merge"], "skipped");
    }

    #[test]
    fn started_appends_a_start_entry_marking_a_resume_to_the_mailbox_beside_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("loopherd/ledger.json"));
        let mailboxes = FileMailboxes::at(&dir.path().join("loopherd/reports"));
        let at = humantime::parse_rfc3339("2026-11-02T09:00:00Z").unwrap();
        ledger.started(&mailboxes, "lh-1", at, false).unwrap();
        ledger.started(&mailboxes, "lh-1", at, true).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("loopherd/reports/lh-1/mailbox.jsonl")).unwrap(),
            "{\"at\":\"2026-11-02T09:00:00.000000000Z\",\"kind\":\"start\"}\n\
             {\"at\":\"2026-11-02T09:00:00.000000000Z\",\"kind\":\"start\",\"resumed\":true}\n"
        );
    }

    #[test]
    fn started_clears_the_member_s_awaiting_marks() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("loopherd/ledger.json"));
        let reports = dir.path().join("loopherd/reports");
        crate::awaiting::mark(&report::FileMailboxes::at(&reports), "w1:p1", "lh-1").unwrap();
        crate::awaiting::mark(&report::FileMailboxes::at(&reports), "w1:p2", "lh-2").unwrap();
        let at = humantime::parse_rfc3339("2026-11-02T09:00:00Z").unwrap();

        assert_eq!(
            ledger
                .started(&FileMailboxes::at(&reports), "lh-1", at, true)
                .unwrap(),
            None
        );

        assert!(!reports.join(".awaiting-w1%3Ap1").exists());
        assert!(reports.join(".awaiting-w1%3Ap2").exists());
    }

    #[test]
    fn started_records_the_start_and_warns_of_a_mark_it_can_t_clear() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = FileLedger::new(dir.path().join("loopherd/ledger.json"));
        let reports = dir.path().join("loopherd/reports");
        crate::awaiting::mark(&report::FileMailboxes::at(&reports), "w1:p1", "lh-1").unwrap();
        fs::remove_file(reports.join(".awaiting-w1%3Ap1.lock")).unwrap();
        fs::create_dir(reports.join(".awaiting-w1%3Ap1.lock")).unwrap();
        let at = humantime::parse_rfc3339("2026-11-02T09:00:00Z").unwrap();

        let warning = ledger
            .started(&FileMailboxes::at(&reports), "lh-1", at, false)
            .unwrap()
            .unwrap();

        assert!(
            warning.starts_with("its awaiting marks weren't all cleared: "),
            "{warning}"
        );
        let (entries, _) = FileMailboxes::at(&reports).history("lh-1").unwrap();
        assert!(matches!(
            entries[..],
            [Entry {
                body: Body::Start { resumed: false },
                ..
            }]
        ));
    }
}
