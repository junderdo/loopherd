//! `loopherd report` and `loopherd reports`: a mailbox members write and the
//! shepherd reads, kept as one JSON-lines file per member. Besides reports it
//! holds `stop` entries from the Stop hook, `start` boundaries from spawn
//! and revive, and herdr's `blocked` and `gone`, which `reports` shows only
//! with `--all`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::authority::{Moved, Step, move_all, move_back};
use crate::ledger::{AgentRecord, Ledger, Process};
use crate::lock::Lock;
use crate::platform::{Create, open_with_mode};
use crate::usage::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Done,
    Question,
    Note,
    /// The member wrote its handoff and waits for `loopherd restart`.
    Handoff,
    /// A lead's gate request, waiting like a question without being one.
    Gate,
    /// A land waiter's word to its lead; never a member's own.
    #[value(skip)]
    Land,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Done => "done",
            Kind::Question => "question",
            Kind::Note => "note",
            Kind::Handoff => "handoff",
            Kind::Gate => "gate",
            Kind::Land => "land",
        }
    }
}

pub struct Reporter<'a> {
    pub own_pane: Option<&'a str>,
    /// The caller and its ancestors, which carry a moved member's old pane id.
    pub own_lineage: &'a [Process],
    /// `$HERDR_SOCKET_PATH`: which herdr the pane belongs to.
    pub own_socket: Option<&'a Path>,
    pub as_name: Option<&'a str>,
}

/// One line of a mailbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at: String,
    /// On a question, that the version which wrote it also records a worker's
    /// answer; older ones recorded only a lead's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answerable: bool,
    #[serde(flatten)]
    pub body: Body,
}

impl Entry {
    pub fn new(at: SystemTime, body: Body) -> Entry {
        Entry {
            at: humantime::format_rfc3339_nanos(at).to_string(),
            answerable: matches!(body, Body::Question { .. }),
            body,
        }
    }

    /// `2026-11-16 10:05`, in UTC like `at`; `at` itself when it won't parse.
    pub fn when(&self) -> String {
        match (self.at.get(..10), self.at.get(11..16)) {
            (Some(day), Some(minute)) => format!("{day} {minute}"),
            _ => self.at.clone(),
        }
    }

    /// Its kind and text, unless it's a `stop`, `start`, `blocked`, `gone` or
    /// `moved`, or another entry loopherd wrote.
    pub fn report(&self) -> Option<(Kind, &str)> {
        match &self.body {
            Body::Done { text } => Some((Kind::Done, text)),
            Body::Question { text } => Some((Kind::Question, text)),
            Body::Note { text } => Some((Kind::Note, text)),
            Body::Handoff { text } => Some((Kind::Handoff, text)),
            Body::Gate { text } => Some((Kind::Gate, text)),
            Body::Land { text } => Some((Kind::Land, text)),
            Body::Stop(_)
            | Body::Answered {}
            | Body::Start { .. }
            | Body::Blocked { .. }
            | Body::Gone { .. }
            | Body::Moved {}
            | Body::Usage { .. }
            | Body::SubagentStart(_)
            | Body::SubagentStop(_)
            | Body::Missing { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Body {
    Done {
        text: String,
    },
    Question {
        text: String,
    },
    Note {
        text: String,
    },
    Handoff {
        text: String,
    },
    Gate {
        text: String,
    },
    Land {
        text: String,
    },
    /// A prompt in a lead's pane answered what it waited on.
    Answered {},
    /// Claude ended a turn; written only by the Stop hook.
    Stop(Stop),
    /// spawn, restart or revive started the member's Claude. A revive
    /// resumes its conversation, so its context carries over.
    Start {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resumed: bool,
    },
    /// herdr showed the member waiting on a dialog; `reason` when the
    /// permission hook saw which.
    Blocked {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// herdr lost the member's pane; `pane`, `tab` or `workspace` when it was
    /// found by that closing, none when the pane exited or a watch saw it go.
    Gone {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    /// herdr moved the member's pane out of the tab or workspace whose close
    /// recorded the `gone` before it, retracting that `gone`.
    Moved {},
    /// The member's tokens, recorded when it retired.
    Usage {
        models: Usage,
    },
    /// The member's Claude launched a subagent; written only by the subagent hook.
    #[serde(rename = "subagent-start")]
    SubagentStart(Subagent),
    /// One of the member's subagents finished.
    #[serde(rename = "subagent-stop")]
    SubagentStop(Subagent),
    /// Only in a joined machine's copy: `count` entries were cut from the
    /// herd's shared state before a sync, through event `seq` of its log,
    /// could copy them.
    Missing {
        count: usize,
        seq: u64,
    },
}

impl Body {
    pub fn report(kind: Kind, text: &str) -> Body {
        let text = text.to_string();
        match kind {
            Kind::Done => Body::Done { text },
            Kind::Question => Body::Question { text },
            Kind::Note => Body::Note { text },
            Kind::Handoff => Body::Handoff { text },
            Kind::Gate => Body::Gate { text },
            Kind::Land => Body::Land { text },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stop {
    /// Work still in flight that can wake Claude again.
    pub background: Tally<Background>,
    pub crons: Tally<u32>,
    /// Set for a StopFailure: the API error that ended the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Claude session that stopped; missing in entries written before LH-70.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Context tokens in use when Claude stopped, when the hook measured them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// The member's context limit, set alongside `context`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// The context window that capped `limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<crate::context::Window>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subagent {
    pub id: String,
    #[serde(rename = "type")]
    pub agent_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The member's Claude session that launched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Claude's `meta.json` for it, which holds its description; Claude writes
    /// it only after the start hook has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<PathBuf>,
}

impl Subagent {
    /// `reviewer  Review PR 325`, or the type alone without a description.
    pub fn label(&self) -> String {
        match &self.description {
            Some(description) => format!("{}  {description}", self.agent_type),
            None => self.agent_type.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Background {
    pub shells: u32,
    pub subagents: u32,
    pub other: u32,
}

/// A count, or `"unknown"` when Claude didn't say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Tally<T> {
    Known(T),
    Unknown(Unknown),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unknown {
    Unknown,
}

/// Appends a report from the member `who` resolves to; returns its name.
pub fn report(
    ledger: &dyn Ledger,
    mailboxes: &dyn Mailboxes,
    who: &Reporter,
    kind: Kind,
    text: &str,
    now: SystemTime,
) -> Result<String> {
    let name = reporter(ledger, who)?;
    mailboxes.append(&name, &Entry::new(now, Body::report(kind, text)))?;
    Ok(name)
}

const DIR: &str = "reports";

/// A mailbox's file in its member's own folder.
const MAILBOX_FILE: &str = "mailbox.jsonl";

/// The time of `name`'s latest report since its latest start, if it is a done
/// report; an unreadable mailbox says none. A restart after a handoff in the
/// run spawned at `spawned` doesn't end the search, and the handoff it
/// answered, with any note between them, doesn't count.
pub fn done_since_start(mailboxes: &dyn Mailboxes, name: &str, spawned: &str) -> Option<String> {
    let Ok((mut entries, _)) = mailboxes.history(name) else {
        return None;
    };
    // An older release may still append to the flat file, which reads first.
    entries.sort_by(|a, b| a.at.cmp(&b.at));
    let mut answered = false;
    for (i, e) in entries.iter().enumerate().rev() {
        match (&e.body, e.report()) {
            (Body::Start { resumed: false }, _) if handoff_restart(&entries[..i], spawned) => {
                answered = true;
            }
            (Body::Start { .. }, _) => return None,
            (_, Some((Kind::Note, _))) if answered => {}
            (_, Some((Kind::Handoff, _))) if answered => answered = false,
            (_, Some((kind, _))) => return (kind == Kind::Done).then(|| e.at.clone()),
            _ => {}
        }
    }
    None
}

/// Whether any report since `record`'s latest start is a done one; an
/// unreadable mailbox says no. A failed start append leaves no mark, so the
/// ledger's `created` and `restarted_at` bound the search too, and one that
/// doesn't parse says no.
pub fn any_done_since_start(mailboxes: &dyn Mailboxes, record: &AgentRecord) -> bool {
    let parse = humantime::parse_rfc3339_weak;
    let restarted = record.restarted_at.as_deref().unwrap_or(&record.created);
    let (Ok(created), Ok(restarted)) = (parse(&record.created), parse(restarted)) else {
        return false;
    };
    let since = created.max(restarted);
    let Ok((mut entries, _)) = mailboxes.history(&record.name) else {
        return false;
    };
    // An older release may still append to the flat file, which reads first.
    entries.sort_by(|a, b| a.at.cmp(&b.at));
    (entries.iter().rev())
        .take_while(|e| !matches!(e.body, Body::Start { .. }))
        .filter(|e| parse(&e.at).is_ok_and(|at| at >= since))
        .any(|e| matches!(e.report(), Some((Kind::Done, _))))
}

/// The entries since the run spawned at `spawned` (its ledger `created`)
/// began; a name fed again keeps its mailbox.
pub fn current_run<'a>(
    history: &'a [Entry],
    spawned: &str,
) -> impl DoubleEndedIterator<Item = &'a Entry> + use<'a> {
    let since = humantime::parse_rfc3339_weak(spawned).ok();
    history.iter().filter(
        move |e| match (since, humantime::parse_rfc3339_weak(&e.at)) {
            (Some(since), Ok(at)) => at >= since,
            _ => true,
        },
    )
}

/// Whether a non-resumed start after `before`, entries in mailbox order,
/// restarted the run spawned at `spawned` (its ledger `created`) from a
/// handoff: its latest report other than a note, looking past revives, is a
/// handoff from that run. A respawn after release can follow an earlier run's
/// handoff too.
pub fn handoff_restart(before: &[Entry], spawned: &str) -> bool {
    let Ok(spawned) = humantime::parse_rfc3339_weak(spawned) else {
        return false;
    };
    before
        .iter()
        .rev()
        .find_map(|e| match (&e.body, e.report()) {
            (Body::Start { resumed: true }, _) => None,
            (Body::Start { .. }, _) => Some(None),
            (_, Some((Kind::Note, _))) => None,
            (_, Some((kind, _))) => Some(Some((kind, e))),
            _ => None,
        })
        .flatten()
        .is_some_and(|(kind, e)| {
            kind == Kind::Handoff
                && humantime::parse_rfc3339_weak(&e.at).is_ok_and(|at| at >= spawned)
        })
}

/// What a [`Mailboxes::rename`] did.
pub struct MovedMailboxes {
    pub moved: Vec<Moved>,
    /// Puts the mailboxes back, and how far each was read.
    pub undo: Box<dyn FnOnce() -> Result<()>>,
}

/// The members' mailboxes and the cursors that read them.
pub trait Mailboxes: std::fmt::Debug + Send + Sync {
    /// Whether `name` has a mailbox in either layout.
    fn has(&self, name: &str) -> bool;
    fn append(&self, name: &str, entry: &Entry) -> Result<()>;
    /// Appends `entry` unless `already` holds for the entries there, read
    /// under the same lock. Returns whether it appended.
    fn append_unless(
        &self,
        name: &str,
        entry: &Entry,
        already: &dyn Fn(&[Entry]) -> bool,
    ) -> Result<bool>;
    /// Every entry in `name`'s mailbox in file order, and what it skipped.
    /// Reads no cursor and takes no lock.
    fn history(&self, name: &str) -> Result<(Vec<Entry>, Skipped)>;
    /// `name`'s mailbox files as they are now, without reading them; fails
    /// when they can't be checked.
    fn version(&self, name: &str) -> Result<MailboxVersion>;
    /// Reads `name`'s mailbox back to its last handoff or start.
    fn since_handoff(&self, name: &str) -> Result<SinceHandoff>;
    /// The reports `filter` selects, one rendered line each, unread only
    /// unless `filter.all`; marks those read. Unread, questions come first.
    fn reports(&self, ledger: &dyn Ledger, filter: &Filter) -> Result<Read>;
    /// [`Mailboxes::reports`], leaving the cursor where it was until the
    /// caller saves `Pending`, once what was read is safely out.
    fn peek_reports(&self, ledger: &dyn Ledger, filter: &Filter) -> Result<(Read, Pending)>;
    /// The unread `done` reports of `names`, by time, on a cursor of their
    /// own that never passes their other reports nor reads behind `reports`'.
    fn peek_dones(&self, names: &[String]) -> Result<(Read, Pending)>;
    /// Each of `names` with an unread `stop`, `blocked` or `gone` entry,
    /// with its whole mailbox so a stop can be judged against what came
    /// before. Saving `Pending` marks everything read on the watch cursor,
    /// which `reports` never moves.
    fn unread_wakes(&self, names: &[String]) -> Result<(Vec<Mailbox>, Pending)>;
    /// The small per-member marks kept beside the mailboxes.
    fn marks(&self) -> Box<dyn Marks + '_>;
    /// Whether its marks of the whole store are its members' own: a copy of
    /// another machine's mailboxes has none of them.
    fn holds_marks(&self) -> bool {
        true
    }
    /// Moves the mailbox of each pair's first name to its second, as `step`
    /// says, with how far each reader has read it, so nothing read comes back
    /// as new and nothing unread is taken as read; refuses when the second
    /// has one. Leaves the first's marks.
    fn rename(&self, _names: &[(String, String)], _step: Step) -> Result<MovedMailboxes> {
        bail!("this store can't rename a mailbox")
    }
    /// Another handle on the same mailboxes, for a holder that outlives this borrow.
    fn shared(&self) -> std::sync::Arc<dyn Mailboxes>;
}

/// The size and modification time of each of a mailbox's two files, `None`
/// for one that isn't there. An append changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxVersion {
    flat: Option<(u64, SystemTime)>,
    current: Option<(u64, SystemTime)>,
}

fn file_version(path: &Path) -> Result<Option<(u64, SystemTime)>> {
    let read = || format!("stat {}", path.display());
    match fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        meta => {
            let meta = meta.with_context(read)?;
            Ok(Some((meta.len(), meta.modified().with_context(read)?)))
        }
    }
}

/// The mailboxes as files in one directory.
#[derive(Clone, Debug)]
pub struct FileMailboxes {
    dir: PathBuf,
}

impl FileMailboxes {
    /// The mailboxes under `reports` in the state dir.
    pub fn in_state(state: &Path) -> FileMailboxes {
        FileMailboxes::at(&local::dir(state))
    }

    /// The mailboxes kept directly in `dir`.
    pub fn at(dir: &Path) -> FileMailboxes {
        FileMailboxes {
            dir: dir.to_path_buf(),
        }
    }
}

impl FileMailboxes {
    /// Everyone with a mailbox here, sorted.
    pub fn names(&self) -> Result<Vec<String>> {
        mailboxes(&self.dir)
    }

    /// [`Mailboxes::reports`] in a directory this process can't write: what
    /// it reads stays unread.
    pub fn reports_left_unread(&self, ledger: &dyn Ledger, filter: &Filter) -> Result<Read> {
        if !self.dir.is_dir() {
            return Ok(Read::default());
        }
        let (read, _) = reports_with(ledger, &self.dir, filter, Locked::Held)?;
        Ok(read)
    }
}

impl Mailboxes for FileMailboxes {
    fn has(&self, name: &str) -> bool {
        has_mailbox(&self.dir, name)
    }

    fn append(&self, name: &str, entry: &Entry) -> Result<()> {
        append(&self.dir, name, entry)
    }

    fn append_unless(
        &self,
        name: &str,
        entry: &Entry,
        already: &dyn Fn(&[Entry]) -> bool,
    ) -> Result<bool> {
        append_unless(&self.dir, name, entry, already)
    }

    fn history(&self, name: &str) -> Result<(Vec<Entry>, Skipped)> {
        history(&self.dir, name)
    }

    fn version(&self, name: &str) -> Result<MailboxVersion> {
        Ok(MailboxVersion {
            flat: file_version(&flat_mailbox_path(&self.dir, name))?,
            current: file_version(&mailbox_path(&self.dir, name))?,
        })
    }

    fn since_handoff(&self, name: &str) -> Result<SinceHandoff> {
        since_handoff(&self.dir, name)
    }

    fn reports(&self, ledger: &dyn Ledger, filter: &Filter) -> Result<Read> {
        reports(ledger, &self.dir, filter)
    }

    fn peek_reports(&self, ledger: &dyn Ledger, filter: &Filter) -> Result<(Read, Pending)> {
        reports_with(ledger, &self.dir, filter, Locked::Take)
    }

    fn peek_dones(&self, names: &[String]) -> Result<(Read, Pending)> {
        unread_dones(&self.dir, names)
    }

    fn unread_wakes(&self, names: &[String]) -> Result<(Vec<Mailbox>, Pending)> {
        unread_wakes(&self.dir, names)
    }

    fn rename(&self, names: &[(String, String)], step: Step) -> Result<MovedMailboxes> {
        rename(&self.dir, names, step)
    }

    fn marks(&self) -> Box<dyn Marks + '_> {
        Box::new(FileMarks { dir: &self.dir })
    }

    fn shared(&self) -> std::sync::Arc<dyn Mailboxes> {
        std::sync::Arc::new(self.clone())
    }
}

/// Per-member marks beside the mailboxes, each `<member>.<kind>`. An empty
/// `member` names a mark of the whole store, `.<kind>`.
pub trait Marks {
    /// Makes the mark unless it exists. Returns whether this call made it.
    fn create_new(&self, member: &str, kind: &str) -> Result<bool>;
    fn exists(&self, member: &str, kind: &str) -> bool;
    /// The mark's stamp, or `None` when there is no mark.
    fn stamp(&self, member: &str, kind: &str) -> Result<Option<Stamp>>;
    /// Removes the mark; one that isn't there is already removed.
    fn remove(&self, member: &str, kind: &str) -> Result<()>;
    /// Every member with a `kind` mark, and its stamp.
    fn list(&self, kind: &str) -> Result<Vec<(String, Stamp)>>;
    /// The kinds of `member`'s marks, sorted, without their locks and staging files.
    #[cfg(test)]
    fn kinds(&self, member: &str) -> Result<Vec<String>> {
        Ok(self.listing()?.kinds(member))
    }
    /// Every member's marks, from one reading of the store.
    fn listing(&self) -> Result<MarkListing>;
    /// The mark's text, or `None` when there is no mark.
    fn read(&self, member: &str, kind: &str) -> Result<Option<String>>;
    /// Replaces the mark's text whole, so a writer killed midway leaves the
    /// old text.
    fn write(&self, member: &str, kind: &str, text: &str) -> Result<()>;
    /// Takes the mark's lock, `<member>.<kind>.lock`, within `wait`, for a
    /// read and change that no other holder interleaves with.
    fn hold(&self, member: &str, kind: &str, wait: Duration) -> Result<Held>;
    /// Takes the mark's lock as [`Marks::hold`] does, or `None` at once if
    /// another holder has it, without looking that holder up.
    fn try_hold(&self, member: &str, kind: &str) -> Result<Option<Held>>;
    /// The store marks named `.<prefix><name>` that hold text, as each
    /// `name`, sorted. An empty one is what an earlier version left on Windows,
    /// where `.awaiting-w2:p8` is a stream of an empty `.awaiting-w2`.
    fn named(&self, prefix: &str) -> Result<Vec<String>>;
    /// Appends `text`, making the mark if there is none. Refuses what
    /// [`Held`]'s writes refuse.
    fn append(&self, member: &str, kind: &str, text: &str) -> Result<()>;
    /// Appends each of `lines` the mark doesn't hold yet, under its lock, so
    /// two calls never split a set of lines between them. Returns how many
    /// it appended.
    fn add_lines(&self, member: &str, kind: &str, lines: &[String]) -> Result<usize>;
}

/// The names of the files beside the mailboxes when [`Marks::listing`] read them.
#[derive(Debug, Default)]
pub struct MarkListing(std::collections::BTreeSet<String>);

impl MarkListing {
    /// The kinds of `member`'s marks, sorted, without their locks and staging files.
    pub fn kinds(&self, member: &str) -> Vec<String> {
        let prefix = format!("{member}.");
        self.0
            .range(prefix.clone()..)
            .map_while(|file| file.strip_prefix(&prefix))
            .filter(|kind| {
                !(kind.is_empty()
                    || *kind == "jsonl"
                    || kind.ends_with(".lock")
                    || kind.ends_with(".new"))
            })
            .map(str::to_string)
            .collect()
    }
}

/// The marks as `<member>.<kind>` files in the mailboxes' directory, their
/// names as [`mark_file`] spells them.
struct FileMarks<'a> {
    dir: &'a Path,
}

/// When a mark was made, told apart from one removed and made again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    inode: u64,
    pub modified: SystemTime,
}

/// The file name of the mark `<member>.<kind>`, as a kind may hold a pane id.
fn mark_file(member: &str, kind: &str) -> String {
    crate::platform::file_name(&format!("{member}.{kind}"))
}

/// The `<member>.<kind>` that [`mark_file`] spelled as `file`. An earlier
/// version's unescaped name comes back as it is.
fn mark_named(file: &str) -> String {
    let mut parts = file.split('%');
    let mut name = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let byte = (part.get(..2)).and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match byte.filter(u8::is_ascii) {
            Some(byte) => {
                name.push(byte.into());
                name += &part[2..];
            }
            None => {
                name.push('%');
                name += part;
            }
        }
    }
    name
}

impl FileMarks<'_> {
    fn path(&self, member: &str, kind: &str) -> PathBuf {
        self.dir.join(mark_file(member, kind))
    }

    /// Where a version before [`mark_file`] kept the mark, if elsewhere. Only
    /// marks keyed by a pane id differ, and they change only under
    /// [`Marks::hold`], which moves one here to its new name. On Windows that
    /// name is a stream, which can't be listed, and which only NTFS takes, so
    /// it is given only when there is one.
    fn earlier_path(&self, member: &str, kind: &str) -> Option<PathBuf> {
        let name = format!("{member}.{kind}");
        if name == mark_file(member, kind) || name.contains('/') {
            return None;
        }
        let earlier = self.dir.join(&name);
        #[cfg(windows)]
        if mark_file(member, kind) != name.replacen(':', "%3A", 1) || !earlier.exists() {
            return None;
        }
        Some(earlier)
    }

    /// Moves a mark at its earlier path to its new one, which `held` holds,
    /// replacing any there: only an earlier version still running can have
    /// written it since.
    fn adopt_earlier(&self, member: &str, kind: &str, held: &Held) -> Result<()> {
        let Some(earlier) = self.earlier_path(member, kind) else {
            return Ok(());
        };
        #[cfg(unix)]
        let moved = fs::rename(&earlier, &held.path);
        // A stream can't be renamed to a file.
        #[cfg(windows)]
        let moved = {
            let Some(text) = read_regular(&earlier)? else {
                return Ok(());
            };
            held.write(&text)?;
            fs::remove_file(&earlier)
        };
        match moved {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("move {}", earlier.display()))
            }
            _ => Ok(()),
        }
    }

    fn create_dir(&self) -> Result<()> {
        fs::create_dir_all(self.dir).with_context(|| format!("create {}", self.dir.display()))
    }

    fn add_lines_within(
        &self,
        member: &str,
        kind: &str,
        lines: &[String],
        wait: Duration,
    ) -> Result<usize> {
        self.create_dir()?;
        let path = self.path(member, kind);
        let file = open_plain(&path, OpenOptions::new().read(true).append(true))?;
        let mut held = Lock::wait_keeping_contents(file, &path, wait)
            .with_context(|| format!("lock {}", path.display()))?;
        let mut text = String::new();
        held.read_to_string(&mut text)
            .with_context(|| format!("read {}", path.display()))?;
        let mut new: Vec<&str> = vec![];
        for line in lines {
            if !text.lines().any(|l| l == line) && !new.contains(&line.as_str()) {
                new.push(line);
            }
        }
        if !new.is_empty() {
            // One write, so a failure usually leaves none of them added.
            let text = new.join("\n") + "\n";
            held.write_all(text.as_bytes())
                .with_context(|| format!("write {}", path.display()))?;
        }
        Ok(new.len())
    }
}

impl Marks for FileMarks<'_> {
    fn create_new(&self, member: &str, kind: &str) -> Result<bool> {
        self.create_dir()?;
        let path = self.path(member, kind);
        let mut options = OpenOptions::new();
        options.write(true);
        match open_with_mode(&mut options, &path, MARK_MODE, Create::New) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e).with_context(|| format!("create {}", path.display())),
        }
    }

    fn exists(&self, member: &str, kind: &str) -> bool {
        // The earlier path first, or a holder moving it between the two looks hides it.
        (self.earlier_path(member, kind)).is_some_and(|earlier| earlier.exists())
            || self.path(member, kind).exists()
    }

    fn stamp(&self, member: &str, kind: &str) -> Result<Option<Stamp>> {
        stamp(&self.path(member, kind))
    }

    fn remove(&self, member: &str, kind: &str) -> Result<()> {
        let path = self.path(member, kind);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    fn list(&self, kind: &str) -> Result<Vec<(String, Stamp)>> {
        let entries = match fs::read_dir(self.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            entries => entries.with_context(|| format!("read {}", self.dir.display()))?,
        };
        let mut marks = vec![];
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", self.dir.display()))?;
            let name = mark_named(&entry.file_name().to_string_lossy());
            let Some(member) = name.strip_suffix(kind).and_then(|n| n.strip_suffix('.')) else {
                continue;
            };
            if let Some(stamp) = stamp(&entry.path())? {
                marks.push((member.to_string(), stamp));
            }
        }
        Ok(marks)
    }

    fn listing(&self) -> Result<MarkListing> {
        let entries = match fs::read_dir(self.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(MarkListing::default()),
            entries => entries.with_context(|| format!("read {}", self.dir.display()))?,
        };
        let mut files = std::collections::BTreeSet::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", self.dir.display()))?;
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                files.insert(mark_named(&entry.file_name().to_string_lossy()));
            }
        }
        Ok(MarkListing(files))
    }

    fn read(&self, member: &str, kind: &str) -> Result<Option<String>> {
        // The earlier path first, as in `exists`, and as what is there after a
        // hold is newer.
        if let Some(earlier) = self.earlier_path(member, kind)
            && let Some(text) = read_regular(&earlier)?
        {
            return Ok(Some(text));
        }
        read_regular(&self.path(member, kind))
    }

    fn write(&self, member: &str, kind: &str, text: &str) -> Result<()> {
        self.hold(member, kind, crate::lock::BRIEF)?.write(text)
    }

    fn hold(&self, member: &str, kind: &str, wait: Duration) -> Result<Held> {
        let given_up = Instant::now() + wait;
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(held) = self.try_hold(member, kind)? {
                return Ok(held);
            }
            if Instant::now() >= given_up {
                let lock = self.path(member, &format!("{kind}.lock"));
                let holder =
                    open_regular(&lock).map_or_else(|_| String::new(), |f| crate::lock::holder(&f));
                bail!(
                    "{} stayed locked for {}{holder}",
                    lock.display(),
                    humantime::format_duration(wait)
                );
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }

    fn try_hold(&self, member: &str, kind: &str) -> Result<Option<Held>> {
        self.create_dir()?;
        let lock = self.path(member, &format!("{kind}.lock"));
        let file = open_regular(&lock)?;
        let taken = Lock::try_take(file).with_context(|| format!("lock {}", lock.display()))?;
        let Some(lock) = taken else {
            return Ok(None);
        };
        let held = Held {
            path: self.path(member, kind),
            new: self.path(member, &format!("{kind}.new")),
            _lock: lock,
        };
        self.adopt_earlier(member, kind, &held)?;
        Ok(Some(held))
    }

    fn named(&self, prefix: &str) -> Result<Vec<String>> {
        let entries = match fs::read_dir(self.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            entries => entries.with_context(|| format!("read {}", self.dir.display()))?,
        };
        let mut names = vec![];
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", self.dir.display()))?;
            let file = entry.file_name();
            let file = file.to_str().map(mark_named).unwrap_or_default();
            let name = (file.strip_prefix('.'))
                .and_then(|n| n.strip_prefix(prefix))
                .filter(|n| !n.ends_with(".lock") && !n.ends_with(".new"));
            if let Some(name) = name {
                // By path, as Windows' directory entries can lag a file's size.
                if fs::metadata(entry.path()).is_ok_and(|m| m.len() > 0) {
                    names.push(name.to_string());
                }
            }
        }
        // A mark can be there under its earlier name too.
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn append(&self, member: &str, kind: &str, text: &str) -> Result<()> {
        self.create_dir()?;
        let path = self.path(member, kind);
        open_plain(&path, OpenOptions::new().append(true))?
            .write_all(text.as_bytes())
            .with_context(|| format!("write {}", path.display()))
    }

    fn add_lines(&self, member: &str, kind: &str, lines: &[String]) -> Result<usize> {
        self.add_lines_within(member, kind, lines, crate::lock::BRIEF)
    }
}

/// A mark whose lock is held until this drops. Its reads and writes refuse a
/// link or anything but a plain file planted in their path, as a lead that can
/// write the mailboxes directory could plant for an unsandboxed broker to write
/// through, or a FIFO to block it.
pub struct Held {
    path: PathBuf,
    new: PathBuf,
    _lock: Lock,
}

impl Held {
    /// The mark's text, or `None` when there is no mark.
    pub fn read(&self) -> Result<Option<String>> {
        read_regular(&self.path)
    }

    /// Replaces the text whole, so a writer killed midway leaves the old text.
    pub fn write(&self, text: &str) -> Result<()> {
        let mut file = open_regular(&self.new)?;
        file.set_len(0)
            .and_then(|()| file.write_all(text.as_bytes()))
            .with_context(|| format!("write {}", self.new.display()))?;
        fs::rename(&self.new, &self.path).with_context(|| format!("write {}", self.path.display()))
    }

    /// Makes the mark if there is none, leaving any text it holds.
    pub fn touch(&self) -> Result<()> {
        open_regular(&self.path).map(drop)
    }

    /// Removes the mark; one that isn't there is already removed.
    pub fn remove(&self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", self.path.display()))
            }
            _ => Ok(()),
        }
    }
}

/// Every mark, lock and staging file is made owner-only, whichever call makes it.
const MARK_MODE: u32 = 0o600;

/// Opens or creates `path` to write, and to read a lock's holder from, refusing
/// what [`open_plain`] refuses.
fn open_regular(path: &Path) -> Result<fs::File> {
    open_plain(
        path,
        OpenOptions::new().read(true).write(true).truncate(false),
    )
}

/// `path`'s text, or `None` when there is none, refusing what [`plain_file`] refuses.
fn read_regular(path: &Path) -> Result<Option<String>> {
    let mut file = match plain_file_to_read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        file => file.with_context(|| format!("open {}", path.display()))?,
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(Some(text))
}

/// Opens `path` with `options`, creating it if missing, refusing what
/// [`plain_file`] refuses.
pub(crate) fn open_plain(path: &Path, options: &mut OpenOptions) -> Result<fs::File> {
    plain_file(path, options, Create::IfMissing).with_context(|| format!("open {}", path.display()))
}

/// Opens `path` to read, making nothing, refusing what [`plain_file`] refuses.
pub(crate) fn plain_file_to_read(path: &Path) -> std::io::Result<fs::File> {
    plain_file(path, OpenOptions::new().read(true), Create::Never)
}

/// Opens `path` with `options`, refusing a symlink or junction, a FIFO, a hard
/// link or anything else but a plain file, without blocking on a FIFO.
fn plain_file(path: &Path, options: &mut OpenOptions, create: Create) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    let options = std::os::unix::fs::OpenOptionsExt::custom_flags(
        options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    let options = std::os::windows::fs::OpenOptionsExt::custom_flags(
        options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let file = match open_with_mode(options, path, MARK_MODE, create) {
        // ELOOP is a link at `path` itself only when its own entry is one.
        #[cfg(unix)]
        Err(e)
            if e.raw_os_error() == Some(libc::ELOOP)
                && path.symlink_metadata().is_ok_and(|m| m.is_symlink()) =>
        {
            return Err(not_plain());
        }
        // A FIFO with no reader refuses a nonblocking write open.
        #[cfg(unix)]
        Err(e)
            if e.raw_os_error() == Some(libc::ENXIO)
                && (path.symlink_metadata())
                    .is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_fifo(&m.file_type())) =>
        {
            return Err(not_plain());
        }
        // Windows refuses to open a directory before its type can be checked,
        // and calls a junction or directory symlink a link, not a directory.
        #[cfg(windows)]
        Err(e)
            if e.kind() == ErrorKind::PermissionDenied
                && (path.symlink_metadata()).is_ok_and(|m| m.is_dir() || m.is_symlink()) =>
        {
            return Err(not_plain());
        }
        file => file?,
    };
    refuse_unless_plain(file)
}

/// Refuses `file` unless it is a plain file with one name. One with none was
/// removed between its open and this check, so it is refused as missing.
fn refuse_unless_plain(file: fs::File) -> std::io::Result<fs::File> {
    if !file.metadata()?.is_file() {
        return Err(not_plain());
    }
    match links(&file)? {
        0 => Err(std::io::Error::new(ErrorKind::NotFound, Removed)),
        1 => Ok(file),
        _ => Err(not_plain()),
    }
}

#[cfg(unix)]
fn links(file: &fs::File) -> std::io::Result<u64> {
    Ok(std::os::unix::fs::MetadataExt::nlink(&file.metadata()?))
}

#[cfg(windows)]
fn links(file: &fs::File) -> std::io::Result<u64> {
    Ok(crate::platform::file_id(file)?.links)
}

fn not_plain() -> std::io::Error {
    std::io::Error::other(NotPlain)
}

#[derive(Debug)]
struct NotPlain;

impl std::fmt::Display for NotPlain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("isn't a plain file")
    }
}

impl std::error::Error for NotPlain {}

/// Whether `e` refused a link, FIFO, hard link or directory at the path,
/// which no change of mode lets through.
pub fn refused_as_not_plain(e: &anyhow::Error) -> bool {
    (e.chain())
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>()?.get_ref())
        .any(|inner| inner.is::<NotPlain>())
}

#[derive(Debug)]
struct Removed;

impl std::fmt::Display for Removed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("was removed as it was opened")
    }
}

impl std::error::Error for Removed {}

/// How to fix a mailbox file at `path` that `e` couldn't read. A link, FIFO,
/// hard link or directory there is refused whatever its mode, so it has to go.
pub fn unreadable_fix(path: impl std::fmt::Display, e: &anyhow::Error) -> String {
    if refused_as_not_plain(e) {
        format!("remove or replace {path} with a plain file")
    } else {
        format!("make {path} readable")
    }
}

#[cfg(windows)]
fn stamp(path: &Path) -> Result<Option<Stamp>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    // Access 0 reads metadata only, so no writer's sharing mode refuses it.
    let opened = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
    };
    let stat = || format!("stat {}", path.display());
    Ok(Some(Stamp {
        inode: crate::platform::file_id(&file).with_context(stat)?.index,
        modified: file
            .metadata()
            .and_then(|m| m.modified())
            .with_context(stat)?,
    }))
}

#[cfg(unix)]
fn stamp(path: &Path) -> Result<Option<Stamp>> {
    use std::os::unix::fs::MetadataExt;
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(Stamp {
            inode: meta.ino(),
            modified: meta
                .modified()
                .with_context(|| format!("read {}'s mtime", path.display()))?,
        })),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

/// Mailbox paths on this machine, for a path printed or deleted: under
/// [`local::dir`] of the state dir from `EmbeddedAuthority::local_paths`.
pub mod local {
    use std::path::{Path, PathBuf};

    /// The mailboxes' directory under `state`.
    pub fn dir(state: &Path) -> PathBuf {
        state.join(super::DIR)
    }

    pub fn mailbox(dir: &Path, name: &str) -> PathBuf {
        super::mailbox_path(dir, name)
    }

    pub fn flat_mailbox(dir: &Path, name: &str) -> PathBuf {
        super::flat_mailbox_path(dir, name)
    }

    pub fn file(dir: &Path, name: &str, file: super::MailboxFile) -> PathBuf {
        match file {
            super::MailboxFile::Flat => flat_mailbox(dir, name),
            super::MailboxFile::Current => mailbox(dir, name),
        }
    }

    /// The directory holding `name`'s mailbox.
    pub fn mailbox_dir(dir: &Path, name: &str) -> PathBuf {
        dir.join(name)
    }

    /// The files holding `name`'s mailbox: those that exist, or where its
    /// next report goes when neither does.
    pub fn shown_mailbox(dir: &Path, name: &str) -> String {
        super::shown_mailbox(dir, name)
    }
}

/// Where `name`'s reports are appended: a directory of its own under `dir`,
/// so a sandbox can allow one agent's mailbox without the others.
fn mailbox_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).join(MAILBOX_FILE)
}

/// Where older releases kept `name`'s mailbox. It no longer grows, and is
/// read as the start of the mailbox, so cursor offsets into it stay valid.
fn flat_mailbox_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.jsonl"))
}

/// Whether `name` has a mailbox in either layout.
fn has_mailbox(dir: &Path, name: &str) -> bool {
    mailbox_path(dir, name).exists() || flat_mailbox_path(dir, name).exists()
}

fn rename(dir: &Path, names: &[(String, String)], step: Step) -> Result<MovedMailboxes> {
    let mut pairs = vec![];
    for (from, to) in names {
        // Removes only an empty folder, which holds no mailbox to keep.
        let _ = fs::remove_dir(dir.join(to));
        pairs.push((dir.join(from), dir.join(to)));
        pairs.push((flat_mailbox_path(dir, from), flat_mailbox_path(dir, to)));
    }
    if step == Step::Check {
        let moved = move_all(&pairs, step)?;
        return Ok(MovedMailboxes {
            moved,
            undo: Box::new(|| Ok(())),
        });
    }
    // Every wait comes before anything moves, and no reader sees it half done.
    let mut cursors = vec![];
    for cursor in Cursor::ALL {
        if dir.join(cursor.file()).exists() {
            let lock = cursor.lock(dir)?;
            cursors.push((cursor, lock, cursor.load(dir)?));
        }
    }
    let saved: Vec<_> = cursors
        .iter()
        .map(|(cursor, _, offsets)| (*cursor, offsets.of(names)))
        .collect();
    let mut rename = || {
        for (cursor, _, offsets) in &mut cursors {
            if offsets.forget_removed(dir, names) {
                cursor.save(dir, offsets)?;
            }
        }
        let moved = move_all(&pairs, step)?;
        let renamed =
            cursors
                .iter_mut()
                .try_for_each(|(cursor, _, offsets)| match offsets.rename(names) {
                    true => cursor.save(dir, offsets),
                    false => Ok(()),
                });
        match renamed {
            Ok(()) => Ok(moved),
            Err(e) => Err(match move_back(&moved) {
                Ok(()) => e,
                Err(left) => e.context(format!("{left:#}")),
            }),
        }
    };
    let moved = match rename() {
        Ok(moved) => moved,
        Err(e) => {
            drop(cursors);
            return Err(match restore_offsets(dir, names, &saved) {
                Ok(()) => e,
                Err(left) => e.context(format!("{left:#}")),
            });
        }
    };
    let (dir, names, back) = (dir.to_path_buf(), names.to_vec(), moved.clone());
    Ok(MovedMailboxes {
        moved,
        undo: Box::new(move || {
            let offsets = restore_offsets(&dir, &names, &saved);
            move_back(&back).and(offsets)
        }),
    })
}

/// Has `replace` write another file in place of `name`'s mailbox in `dir`, the
/// first `same` bytes of both being alike, and each cursor further on read from
/// there again: an entry may stand before it that it never read.
pub fn replace_mailbox(
    dir: &Path,
    name: &str,
    same: usize,
    replace: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let [_, key] = mailbox_keys(name);
    let mut held = vec![];
    for cursor in Cursor::ALL {
        held.push(cursor.lock(dir)?);
        let mut offsets = cursor.load(dir)?;
        if offsets.read_to(&key) > same {
            offsets.0.insert(key.clone(), same);
            cursor.save(dir, &offsets)?;
        }
    }
    replace()
}

/// Makes each cursor's offsets of `names`, old and new, `saved`'s again.
fn restore_offsets(
    dir: &Path,
    names: &[(String, String)],
    saved: &[(Cursor, Offsets)],
) -> Result<()> {
    for (cursor, saved) in saved {
        let _lock = cursor.lock(dir)?;
        let mut offsets = cursor.load(dir)?;
        if offsets.of(names).0 == saved.0 {
            continue;
        }
        for key in offset_keys(names) {
            offsets.0.remove(&key);
        }
        offsets.0.extend(saved.0.clone());
        cursor.save(dir, &offsets)?;
    }
    Ok(())
}

/// The offsets' key for `name`'s flat mailbox, then for the one in its folder.
fn mailbox_keys(name: &str) -> [String; 2] {
    [name.to_string(), format!("{name}/{MAILBOX_FILE}")]
}

/// Every key the offsets of `names`' mailboxes, old and new, can have.
fn offset_keys(names: &[(String, String)]) -> impl Iterator<Item = String> {
    names
        .iter()
        .flat_map(|(from, to)| [from, to])
        .flat_map(|name| mailbox_keys(name))
}

/// The files holding `name`'s mailbox, for messages: those that exist, or
/// where its next report goes when neither does.
fn shown_mailbox(dir: &Path, name: &str) -> String {
    let (flat, path) = (flat_mailbox_path(dir, name), mailbox_path(dir, name));
    match (flat.exists(), path.exists()) {
        (true, true) => format!("{} and {}", flat.display(), path.display()),
        (true, false) => flat.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// Opens `name`'s mailbox in `dir` for append, making its directory.
fn open_mailbox(dir: &Path, name: &str) -> Result<(PathBuf, Lock)> {
    let path = mailbox_path(dir, name);
    let parent = dir.join(name);
    fs::create_dir_all(&parent).with_context(|| format!("create {}", parent.display()))?;
    let file = lock_mailbox(&path, crate::lock::BRIEF)?;
    Ok((path, file))
}

fn append(dir: &Path, name: &str, entry: &Entry) -> Result<()> {
    let (path, mut file) = open_mailbox(dir, name)?;
    append_locked(&mut file, &path, entry)
}

fn append_unless(
    dir: &Path,
    name: &str,
    entry: &Entry,
    already: impl Fn(&[Entry]) -> bool,
) -> Result<bool> {
    let (path, mut file) = open_mailbox(dir, name)?;
    let bytes = whole_mailbox(dir, name)?;
    let mut found = vec![];
    parse(dir, name, &bytes, &mut found, &mut vec![]);
    let entries: Vec<Entry> = found.into_iter().map(|(_, e)| e).collect();
    if already(&entries) {
        return Ok(false);
    }
    append_locked(&mut file, &path, entry)?;
    Ok(true)
}

fn append_locked(file: &mut fs::File, path: &Path, entry: &Entry) -> Result<()> {
    let mut bytes = vec![];
    // A torn last line would swallow this entry; start it on a line of its own.
    if !ends_in_newline(file).with_context(|| format!("read {}", path.display()))? {
        bytes.push(b'\n');
    }
    serde_json::to_writer(&mut bytes, entry)?;
    bytes.push(b'\n');
    // One write, so concurrent writers' lines never interleave.
    let written = file
        .write(&bytes)
        .with_context(|| format!("append to {}", path.display()))?;
    if written != bytes.len() {
        bail!("short write to {}", path.display());
    }
    Ok(())
}

/// Opens `path` for append, locked within `wait` so no other writer is
/// mid-copy while we read the last byte.
fn lock_mailbox(path: &Path, wait: Duration) -> Result<Lock> {
    let file = open_plain(path, OpenOptions::new().read(true).append(true))?;
    Lock::wait_keeping_contents(file, path, wait)
        .with_context(|| format!("lock {}", path.display()))
}

/// True for an empty file too.
fn ends_in_newline(file: &mut fs::File) -> std::io::Result<bool> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(true);
    }
    let mut last = [0];
    crate::platform::read_exact_at(file, &mut last, len - 1)?;
    Ok(last[0] == b'\n')
}

/// The non-retired member of the herdr at `socket` that a process with
/// `$HERDR_PANE_ID` set to `own_pane` and `lineage` as itself and its ancestors runs in. Pane ids repeat across herdr sessions,
/// so an entry recorded without a socket matches only a caller that has none
/// either, and one hosted on a machine other than `here` matches none.
pub fn member_of_own_pane<'a>(
    entries: &'a BTreeMap<String, AgentRecord>,
    own_pane: &str,
    lineage: &[Process],
    socket: Option<&Path>,
    here: Option<&str>,
) -> Option<&'a AgentRecord> {
    entries.values().find(|e| {
        !e.retired
            && e.hosted_elsewhere(here).is_none()
            && e.is_own_pane(own_pane, lineage)
            && e.socket.is_some() == socket.is_some()
            && e.on_herdr(socket)
    })
}

/// The non-retired member of the herdr at `socket`, hosted `here`, in the
/// pane herdr now calls `pane`, which a move to another workspace changes.
pub fn member_in<'a>(
    entries: &'a BTreeMap<String, AgentRecord>,
    pane: &str,
    socket: Option<&Path>,
    here: Option<&str>,
) -> Option<&'a AgentRecord> {
    entries.values().find(|e| {
        !e.retired
            && e.hosted_elsewhere(here).is_none()
            && e.pane_id == pane
            && e.socket.is_some() == socket.is_some()
            && e.on_herdr(socket)
    })
}

pub fn reporter(ledger: &dyn Ledger, who: &Reporter) -> Result<String> {
    let entries = ledger.entries()?;
    if let Some(name) = who.as_name {
        let entry = entries
            .get(name)
            .ok_or_else(|| anyhow!("{name} is not in the ledger"))?;
        if entry.retired {
            bail!("{name} is retired");
        }
        return Ok(entry.name.clone());
    }
    let pane = who.own_pane.context("no HERDR_PANE_ID; pass --as <name>")?;
    member_of_own_pane(
        &entries,
        pane,
        who.own_lineage,
        who.own_socket,
        ledger.host(),
    )
    .map(|e| e.name.clone())
    .ok_or_else(|| match who.own_socket {
        Some(socket) => anyhow!("pane {pane} of {} is not a member", socket.display()),
        None => anyhow!("pane {pane} is not a member"),
    })
}

#[derive(Default)]
pub struct Read {
    pub lines: Vec<String>,
    pub warnings: Vec<String>,
    /// The entries behind `lines`, each with its member's name.
    pub entries: Vec<(String, Entry)>,
}

impl Read {
    /// Adds `more`, read elsewhere with a filter like `filter`, ordered and cut as one read is.
    pub fn merge(&mut self, more: Read, filter: &Filter) {
        self.entries.extend(more.entries);
        self.warnings.extend(more.warnings);
        match filter.all {
            true => {
                self.entries.sort_by(|(_, a), (_, b)| a.at.cmp(&b.at));
                if let Some(tail) = filter.tail {
                    let cut = self.entries.len().saturating_sub(tail.get());
                    self.entries.drain(..cut);
                }
            }
            false => questions_first(&mut self.entries),
        }
        self.render();
    }

    fn render(&mut self) {
        let lines = self.entries.iter().flat_map(|(name, e)| render(name, e));
        self.lines = lines.collect();
    }

    /// Names each of `members`, whose reports these are, for its line: one
    /// that records who started it `<member> (by <person>)`, and one named as
    /// one of `others`, listed beside it, `<herd>/<member>`.
    pub fn name_members(
        &mut self,
        members: &BTreeMap<String, AgentRecord>,
        others: &BTreeMap<String, AgentRecord>,
    ) {
        for (name, _) in &mut self.entries {
            let Some(member) = members.get(name) else {
                continue;
            };
            let herd = member.herd.as_ref().filter(|_| others.contains_key(name));
            if let Some(herd) = herd {
                *name = format!("{herd}/{name}");
            }
            if let Some(started_by) = &member.started_by {
                name.push_str(&format!(" (by {})", started_by.name));
            }
        }
        self.render();
    }
}

/// Unread reports in the order they are shown: questions first, then by time.
fn questions_first(entries: &mut [(String, Entry)]) {
    entries.sort_by(|(_, a), (_, b)| {
        let question = |e: &Entry| e.report().is_some_and(|(k, _)| k == Kind::Question);
        (!question(a), &a.at).cmp(&(!question(b), &b.at))
    });
}

pub struct Filter<'a> {
    pub names: &'a [String],
    pub herd: Option<&'a str>,
    /// Full history, `stop` and `start` entries included, leaving the cursor alone.
    pub all: bool,
    /// With `all`, only entries at or after this time; ignored without it,
    /// since unread reports it hid would still be marked read.
    pub since: Option<SystemTime>,
    /// With `all`, only the last this many entries after the other filters;
    /// ignored without it.
    pub tail: Option<NonZeroUsize>,
}

fn reports(ledger: &dyn Ledger, dir: &Path, filter: &Filter) -> Result<Read> {
    // Held from read to save, so concurrent readers print each report once.
    if !dir.is_dir() {
        return Ok(Read::default());
    }
    let _lock = match filter.all {
        true => None,
        false => Some(Cursor::Reports.lock(dir)?),
    };
    let (read, pending) = reports_with(ledger, dir, filter, Locked::Held)?;
    pending.save_with(Locked::Held)?;
    Ok(read)
}

/// `reports --since`: anything `stats --since` takes, a time as `reports`
/// prints it (`2026-11-01 12:00 UTC`), or a span such as `30m`, `2h` or `1d`
/// back from `now`.
pub fn parse_since(value: &str, now: SystemTime) -> Result<SystemTime> {
    const ACCEPTED: &str = "a date (2026-11-01), RFC 3339 time (2026-11-01T12:00:00Z), \
                            printed time (2026-11-01 12:00 UTC) \
                            or span back from now (30m, 2h, 1d)";
    if let Some((date, time)) = value.strip_suffix(" UTC").and_then(|v| v.split_once(' ')) {
        return crate::stats::parse_moment(&format!("{date}T{time}:00Z"), ACCEPTED)
            .map_err(|_| anyhow!("{value:?} is not {ACCEPTED}"));
    }
    let Some((count, unit)) = value
        .strip_suffix(['m', 'h', 'd'])
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map(|n| (n, &value[n.len()..]))
    else {
        return crate::stats::parse_moment(value, ACCEPTED);
    };
    let unit_secs = match unit {
        "m" => 60,
        "h" => 3600,
        _ => 86_400,
    };
    count
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit_secs))
        .and_then(|secs| now.checked_sub(Duration::from_secs(secs)))
        .ok_or_else(|| anyhow!("{value:?} is not {ACCEPTED}"))
}

/// Whether the caller already holds the cursor's lock.
#[derive(Clone, Copy)]
enum Locked {
    /// It does, or it moves no cursor.
    Held,
    Take,
}

fn reports_with(
    ledger: &dyn Ledger,
    dir: &Path,
    filter: &Filter,
    locked: Locked,
) -> Result<(Read, Pending)> {
    let mut names = mailboxes(dir)?;
    if !filter.names.is_empty() {
        names.retain(|n| filter.names.contains(n));
    }
    if let (Some(herd), false) = (filter.herd, names.is_empty()) {
        let entries = ledger.entries()?;
        let locks = crate::lfs_lock::mailbox(herd);
        names.retain(|n| {
            let of_herd = |e: &AgentRecord| e.herd.as_deref() == Some(herd);
            *n == locks || entries.get(n).is_some_and(of_herd)
        });
    }
    let ((mut found, warnings), pending) = match filter.all {
        true => (
            read_all(dir, &names),
            Pending::nothing(Cursor::Reports, dir),
        ),
        false => Cursor::Reports.read(dir, &names, locked, |e| {
            e.report().is_some() || matches!(e.body, Body::Missing { .. })
        })?,
    };
    if filter.all {
        if let Some(since) = filter.since {
            found.retain(|(_, e)| humantime::parse_rfc3339_weak(&e.at).is_ok_and(|at| at >= since));
        }
        if let Some(tail) = filter.tail {
            found.drain(..found.len().saturating_sub(tail.get()));
        }
    } else {
        questions_first(&mut found);
    }
    let read = Read {
        lines: found
            .iter()
            .flat_map(|(name, entry)| render(name, entry))
            .collect(),
        warnings,
        entries: found,
    };
    Ok((read, pending))
}

fn unread_dones(dir: &Path, names: &[String]) -> Result<(Read, Pending)> {
    let names: Vec<String> = mailboxes(dir)?
        .into_iter()
        .filter(|n| names.contains(n))
        .collect();
    let ((mut found, warnings), pending) = Cursor::Done.read(dir, &names, Locked::Take, |e| {
        matches!(e.body, Body::Done { .. })
    })?;
    found.sort_by(|(_, a), (_, b)| a.at.cmp(&b.at));
    let read = Read {
        lines: (found.iter())
            .flat_map(|(name, entry)| render(name, entry))
            .collect(),
        warnings,
        entries: found,
    };
    Ok((read, pending))
}

fn unread_wakes(dir: &Path, names: &[String]) -> Result<(Vec<Mailbox>, Pending)> {
    let names: Vec<String> = mailboxes(dir)?
        .into_iter()
        .filter(|n| names.contains(n))
        .collect();
    let mut stops = vec![];
    // `reports` warns about bad lines and unreadable mailboxes; its cursor
    // reads the same bytes.
    let (pending, _) = Cursor::Watch.peek(dir, &names, Locked::Take, |name, read, unread| {
        let mut entries = vec![];
        parse(dir, name, unread, &mut entries, &mut vec![]);
        let wakes = |e: &Entry| {
            matches!(
                e.body,
                Body::Stop(_) | Body::Blocked { .. } | Body::Gone { .. }
            )
        };
        if !entries.iter().any(|(_, e)| wakes(e)) {
            return;
        }
        // Already warned about when it was unread.
        let mut history = vec![];
        parse(dir, name, read, &mut history, &mut vec![]);
        let unread = history.len();
        history.extend(entries);
        stops.push(Mailbox {
            name: name.to_string(),
            entries: history.into_iter().map(|(_, e)| e).collect(),
            unread,
        });
    })?;
    Ok((stops, pending))
}

/// Where a member stands relative to its last handoff report.
#[derive(Debug, PartialEq)]
pub enum SinceHandoff {
    /// No handoff since its last start, not counting a resumed start the
    /// member hasn't acted after once a stop followed its handoff.
    None,
    /// Handed off, and hasn't stopped since.
    NotStopped,
    /// Its last stop after the handoff.
    Stopped(Stop),
}

fn since_handoff(dir: &Path, name: &str) -> Result<SinceHandoff> {
    if !has_mailbox(dir, name) {
        return Ok(SinceHandoff::None);
    }
    let bytes = whole_mailbox(dir, name)?;
    let mut entries = vec![];
    parse(dir, name, &bytes, &mut entries, &mut vec![]);
    // An older release may still append to the flat file, which reads first.
    entries.sort_by(|(_, a), (_, b)| a.at.cmp(&b.at));
    let mut last = None;
    let mut acted = false;
    let mut revived = false;
    for (_, entry) in entries.into_iter().rev() {
        // A revive that the member hasn't acted on since leaves its handoff waiting.
        if matches!(entry.body, Body::Start { resumed: true }) && !acted {
            revived = true;
            continue;
        }
        // loopherd writes notes into members' mailboxes too, so a note isn't the member acting.
        acted |= matches!(
            entry.body,
            Body::Stop(_)
                | Body::SubagentStart(_)
                | Body::SubagentStop(_)
                | Body::Done { .. }
                | Body::Question { .. }
                | Body::Handoff { .. }
                | Body::Gate { .. }
        );
        match entry.body {
            Body::Stop(stop) if last.is_none() => last = Some(stop),
            Body::Handoff { .. } => {
                return Ok(match last {
                    Some(stop) => SinceHandoff::Stopped(stop),
                    // Only a stop before the revive left the handoff waiting.
                    None if revived => SinceHandoff::None,
                    None => SinceHandoff::NotStopped,
                });
            }
            Body::Start { .. } => break,
            _ => {}
        }
    }
    Ok(SinceHandoff::None)
}

/// What `history` read past without failing.
#[derive(Debug, Default)]
pub struct Skipped {
    /// A warning per line that doesn't parse.
    pub bad_lines: Vec<String>,
    /// Why the older flat file, `flat_mailbox_path`, can't be read beside
    /// the new one, which was read regardless.
    pub unreadable_flat_file: Option<anyhow::Error>,
}

impl IntoIterator for Skipped {
    type Item = String;
    type IntoIter = std::vec::IntoIter<String>;

    /// One warning each, the unreadable flat file first.
    fn into_iter(self) -> Self::IntoIter {
        let unreadable = self.unreadable_flat_file.map(|e| format!("{e:#}"));
        let mut warnings: Vec<String> = unreadable.into_iter().collect();
        warnings.extend(self.bad_lines);
        warnings.into_iter()
    }
}

fn history(dir: &Path, name: &str) -> Result<(Vec<Entry>, Skipped)> {
    if !has_mailbox(dir, name) {
        return Ok((vec![], Skipped::default()));
    }
    let (bytes, unreadable_flat_file) = complete_lines(dir, name)?;
    let mut found = vec![];
    let mut bad_lines = vec![];
    parse(dir, name, &bytes, &mut found, &mut bad_lines);
    let skipped = Skipped {
        bad_lines,
        unreadable_flat_file,
    };
    Ok((found.into_iter().map(|(_, e)| e).collect(), skipped))
}

/// Cursor moves read but not yet saved.
#[must_use = "the cursor moves only once saved"]
pub struct Pending {
    cursor: Cursor,
    dir: PathBuf,
    /// Each name's offset as read, and where it moves to.
    moves: Vec<(String, usize, usize)>,
}

impl Pending {
    fn nothing(cursor: Cursor, dir: &Path) -> Pending {
        Pending {
            cursor,
            dir: dir.to_path_buf(),
            moves: vec![],
        }
    }

    /// Moves the cursor, except for a name another reader moved meanwhile.
    pub fn save(self) -> Result<()> {
        self.save_with(Locked::Take)
    }

    fn save_with(self, locked: Locked) -> Result<()> {
        if self.moves.iter().all(|(_, from, to)| from == to) {
            return Ok(());
        }
        let _lock = match locked {
            Locked::Held => None,
            Locked::Take => Some(self.cursor.lock(&self.dir)?),
        };
        let mut offsets = self.cursor.load(&self.dir)?;
        let mut moved = false;
        for (name, from, to) in self.moves {
            if from != to && offsets.read_to(&name) == from {
                offsets.0.insert(name, to);
                moved = true;
            }
        }
        if moved {
            self.cursor.save(&self.dir, &offsets)?;
        }
        Ok(())
    }
}

/// A member's mailbox in file order; `entries[unread..]` are new.
#[derive(Debug)]
pub struct Mailbox {
    pub name: String,
    pub entries: Vec<Entry>,
    pub unread: usize,
}

type Found = (Vec<(String, Entry)>, Vec<String>);

/// Every entry of `names`, by time; an unreadable mailbox is a warning.
fn read_all(dir: &Path, names: &[String]) -> Found {
    let mut found = vec![];
    let mut warnings = vec![];
    for name in names {
        match complete_lines(dir, name) {
            Ok((bytes, unreadable)) => {
                warnings.extend(unreadable.map(|e| format!("{e:#}")));
                parse(dir, name, &bytes, &mut found, &mut warnings);
            }
            Err(e) => warnings.push(format!("{e:#}")),
        }
    }
    found.sort_by(|(_, a), (_, b)| a.at.cmp(&b.at));
    (found, warnings)
}

/// The mailbox's complete lines, each file's in turn, and any warning about
/// an unreadable flat file; a line still being appended has no newline yet.
fn complete_lines(dir: &Path, name: &str) -> Result<(Vec<u8>, Option<anyhow::Error>)> {
    let (segments, warning) = segments(dir, name)?;
    let bytes = segments.into_iter().flat_map(|s| s.bytes).collect();
    Ok((bytes, warning))
}

/// The mailbox's complete lines for a reader that decides on them, so an
/// unreadable flat file is an error rather than a gap.
fn whole_mailbox(dir: &Path, name: &str) -> Result<Vec<u8>> {
    match complete_lines(dir, name)? {
        (_, Some(unreadable)) => Err(unreadable),
        (bytes, None) => Ok(bytes),
    }
}

/// Which of a mailbox's two files: the flat one an older release wrote,
/// or the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxFile {
    Flat,
    Current,
}

/// A mailbox file that could not be read; a failed mailbox read downcasts
/// to it, naming the file that failed.
#[derive(Debug)]
pub struct Unreadable {
    file: MailboxFile,
    path: PathBuf,
    source: std::io::Error,
}

impl Unreadable {
    pub fn file(&self) -> MailboxFile {
        self.file
    }
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not read {}", self.path.display())
    }
}

impl std::error::Error for Unreadable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// One file of a mailbox, cut at its last complete line, under its own
/// cursor key, so growth in one file can't shift the other's offsets.
struct Segment {
    key: String,
    bytes: Vec<u8>,
}

/// The flat file an older release wrote, if any, then the new one, and a
/// warning when the flat file can't be read beside a new one; with neither
/// readable, the read error.
fn segments(dir: &Path, name: &str) -> Result<(Vec<Segment>, Option<anyhow::Error>)> {
    let read = |path: &Path, key: String, file: MailboxFile| {
        let mut bytes = vec![];
        plain_file_to_read(path)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .map_err(|source| Unreadable {
                file,
                path: path.to_path_buf(),
                source,
            })?;
        bytes.truncate(bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1));
        anyhow::Ok(Segment { key, bytes })
    };
    let (flat, path) = (flat_mailbox_path(dir, name), mailbox_path(dir, name));
    let mut found = vec![];
    let mut warning = None;
    if flat.exists() {
        match read(&flat, name.to_string(), MailboxFile::Flat) {
            Ok(segment) => found.push(segment),
            Err(e) if path.exists() => warning = Some(e),
            Err(e) => return Err(e),
        }
    }
    if !flat.exists() || path.exists() {
        // Agent names hold no `/`, so this key can't be another agent's.
        let key = format!("{name}/{MAILBOX_FILE}");
        found.push(read(&path, key, MailboxFile::Current)?);
    }
    Ok((found, warning))
}

fn parse(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    found: &mut Vec<(String, Entry)>,
    warnings: &mut Vec<String>,
) {
    for raw in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice::<Entry>(raw) {
            Ok(entry) => found.push((name.to_string(), entry)),
            Err(e) => warnings.push(format!(
                "skipped a bad line in {}: {e}",
                shown_mailbox(dir, name)
            )),
        }
    }
}

fn mailboxes(dir: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    let mut names = std::collections::BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        match file_name.strip_suffix(".jsonl") {
            Some(name) => names.insert(name.to_string()),
            None if entry.path().join("mailbox.jsonl").exists() => names.insert(file_name),
            None => false,
        };
    }
    Ok(names.into_iter().collect())
}

pub fn render(name: &str, entry: &Entry) -> Vec<String> {
    let when = match entry.when() {
        cut if cut != entry.at => format!("{cut} UTC"),
        stored => stored,
    };
    let (kind, text) = match &entry.body {
        Body::Stop(stop) => match (stop.context, stop.limit) {
            (Some(context), Some(limit)) => (
                "stop",
                format!("{} {}k/{}k", describe(stop), kilo(context), kilo(limit)),
            ),
            _ => ("stop", describe(stop)),
        },
        Body::Start { .. } => return vec![format!("{name} start {when}")],
        Body::Blocked { .. } => return vec![format!("{name} blocked {when}")],
        Body::Gone { .. } => return vec![format!("{name} gone {when}")],
        Body::Moved {} => return vec![format!("{name} moved {when}")],
        Body::Answered {} => return vec![format!("{name} answered {when}")],
        Body::SubagentStart(subagent) => ("subagent-start", subagent.label()),
        Body::SubagentStop(subagent) => ("subagent-stop", subagent.label()),
        Body::Missing { count, .. } => {
            let (entries, them) = match count {
                1 => ("entry", "it"),
                _ => ("entries", "them"),
            };
            let missing = format!(
                "{count} {entries} cut from the herd's shared state before this machine read \
                 {them}; the herd's host has {them}"
            );
            ("missing", missing)
        }
        Body::Usage { models } => {
            let sum = crate::usage::total(models);
            let (read, wrote) = (kilo(sum.read()), kilo(sum.output));
            return vec![format!("{name} usage {when} in {read}k, out {wrote}k")];
        }
        _ => {
            let (kind, text) = entry.report().expect("a report");
            (kind.as_str(), text.to_string())
        }
    };
    let mut body = text.lines();
    let first = body.next().unwrap_or_default();
    let mut out = vec![format!("{name} {kind} {when} {first}")];
    out.extend(body.map(|l| format!("    {l}")));
    out
}

fn kilo(tokens: u64) -> u64 {
    tokens / 1000
}

/// `finished`, `paused: 1 shell, 2 crons`, or what's unknown, after any error.
fn describe(stop: &Stop) -> String {
    let mut parts: Vec<String> = stop.error.iter().map(|e| format!("error {e}")).collect();
    match stop.in_flight() {
        (None, None) => parts.push("finished".into()),
        (pending, unknown) => {
            parts.extend(pending.map(|p| format!("paused: {p}")));
            parts.extend(unknown);
        }
    }
    parts.join("; ")
}

impl Stop {
    /// `finished`, `paused: 1 shell`, or what's unknown, after any error.
    pub fn describe(&self) -> String {
        describe(self)
    }

    /// What may still wake Claude, `1 shell, 2 crons` or `background
    /// unknown`; `None` when nothing is in flight.
    pub fn pending(&self) -> Option<String> {
        let (pending, unknown) = self.in_flight();
        let parts: Vec<String> = pending.into_iter().chain(unknown).collect();
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The counted work in flight, and what Claude didn't say.
    pub fn in_flight(&self) -> (Option<String>, Option<String>) {
        let mut pending = vec![];
        let mut unknown = vec![];
        match self.background {
            Tally::Known(b) => {
                pending.extend(counted(b.shells, "shell"));
                pending.extend(counted(b.subagents, "subagent"));
                pending.extend(counted(b.other, "other task"));
            }
            Tally::Unknown(_) => unknown.push("background"),
        }
        match self.crons {
            Tally::Known(n) => pending.extend(counted(n, "cron")),
            Tally::Unknown(_) => unknown.push("crons"),
        }
        (
            (!pending.is_empty()).then(|| pending.join(", ")),
            (!unknown.is_empty()).then(|| format!("{} unknown", unknown.join(" and "))),
        )
    }
}

fn counted(n: u32, what: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!("1 {what}")),
        n => Some(format!("{n} {what}s")),
    }
}

/// How far into each member's file a reader has read, in bytes. `reports`,
/// the watch's wakes and its attended members' dones each keep their own.
#[derive(Clone, Copy)]
enum Cursor {
    Reports,
    Watch,
    /// `done` reports alone, starting no earlier than `Reports`, which has shown what it passed.
    Done,
}

#[derive(Default, Serialize, Deserialize)]
struct Offsets(BTreeMap<String, usize>);

impl Offsets {
    /// Those of `names`' mailboxes, old and new.
    fn of(&self, names: &[(String, String)]) -> Offsets {
        let held = offset_keys(names).filter_map(|key| self.0.get_key_value(&key));
        Offsets(held.map(|(key, read)| (key.clone(), *read)).collect())
    }

    /// Drops each new name's offset into a mailbox no longer there, which
    /// would pass for how far the one moved there was read. Returns whether
    /// it dropped any.
    fn forget_removed(&mut self, dir: &Path, names: &[(String, String)]) -> bool {
        let before = self.0.len();
        for (_, to) in names {
            let paths = [flat_mailbox_path(dir, to), mailbox_path(dir, to)];
            for (key, path) in mailbox_keys(to).iter().zip(paths) {
                if !path.exists() {
                    self.0.remove(key);
                }
            }
        }
        self.0.len() != before
    }

    /// Makes how far each old name's mailbox was read how far its new
    /// name's was. Returns whether it changed any.
    fn rename(&mut self, names: &[(String, String)]) -> bool {
        let mut renamed = false;
        for (from, to) in names {
            for (from, to) in mailbox_keys(from).iter().zip(mailbox_keys(to)) {
                if let Some(read) = self.0.remove(from) {
                    self.0.insert(to, read);
                    renamed = true;
                }
            }
        }
        renamed
    }
}

impl Cursor {
    const ALL: [Cursor; 3] = [Cursor::Reports, Cursor::Watch, Cursor::Done];

    fn file(self) -> &'static str {
        match self {
            Cursor::Reports => ".cursor",
            Cursor::Watch => ".watch-cursor",
            Cursor::Done => ".done-cursor",
        }
    }

    /// Entries of `names` past the cursor that `keep` selects, in file
    /// order; saving `Pending` moves the cursor past every complete line.
    fn read(
        self,
        dir: &Path,
        names: &[String],
        locked: Locked,
        keep: impl Fn(&Entry) -> bool,
    ) -> Result<(Found, Pending)> {
        let mut found = vec![];
        let mut bad_lines = vec![];
        let (pending, mut warnings) = self.peek(dir, names, locked, |name, _, unread| {
            parse(dir, name, unread, &mut found, &mut bad_lines)
        })?;
        warnings.extend(bad_lines);
        found.retain(|(_, e)| keep(e));
        Ok(((found, warnings), pending))
    }

    /// Calls `visit` with each of `names`' complete lines split at the
    /// cursor, already read then unread; returns the move past them, and a
    /// warning per unreadable mailbox or flat file, whose cursor stays put.
    fn peek(
        self,
        dir: &Path,
        names: &[String],
        locked: Locked,
        mut visit: impl FnMut(&str, &[u8], &[u8]),
    ) -> Result<(Pending, Vec<String>)> {
        let mut pending = Pending::nothing(self, dir);
        let mut unreadable = vec![];
        if names.is_empty() {
            return Ok((pending, unreadable));
        }
        let offsets = match locked {
            Locked::Held => self.load(dir)?,
            Locked::Take => {
                let _lock = self.lock(dir)?;
                self.load(dir)?
            }
        };
        let floor = match self {
            Cursor::Done => Cursor::Reports.load(dir)?,
            Cursor::Reports | Cursor::Watch => Offsets::default(),
        };
        for name in names {
            let segments = match segments(dir, name) {
                Ok((segments, warning)) => {
                    unreadable.extend(warning.map(|e| format!("{e:#}")));
                    segments
                }
                Err(e) => {
                    unreadable.push(format!("{e:#}"));
                    continue;
                }
            };
            let (mut read, mut unread) = (vec![], vec![]);
            for Segment { key, bytes } in segments {
                let from = offsets.read_to(&key);
                // Past the end: the file was truncated or replaced, so all of it is new.
                let in_file = |offset| if offset > bytes.len() { 0 } else { offset };
                let start = in_file(from).max(in_file(floor.read_to(&key)));
                read.extend_from_slice(&bytes[..start]);
                unread.extend_from_slice(&bytes[start..]);
                pending.moves.push((key, from, bytes.len()));
            }
            visit(name, &read, &unread);
        }
        Ok((pending, unreadable))
    }

    /// Held across load and save, so concurrent readers never move it back.
    fn lock(self, dir: &Path) -> Result<Lock> {
        let path = dir.join(format!("{}.lock", self.file()));
        let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }

    fn load(self, dir: &Path) -> Result<Offsets> {
        let path = dir.join(self.file());
        match fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Offsets::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn save(self, dir: &Path, offsets: &Offsets) -> Result<()> {
        let path = dir.join(self.file());
        let tmp = dir.join(format!("{}.{}.tmp", self.file(), std::process::id()));
        fs::write(&tmp, serde_json::to_vec(offsets)?)
            .with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))
    }
}

impl Offsets {
    fn read_to(&self, name: &str) -> usize {
        self.0.get(name).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn a_marks_stamp_holds_while_it_is_unchanged_and_moves_when_it_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let marks = mailboxes.marks();
        marks.write("lh-1", "merges", "one").unwrap();

        let first = marks.stamp("lh-1", "merges").unwrap();
        let again = marks.stamp("lh-1", "merges").unwrap();
        marks.write("lh-1", "merges", "one").unwrap();
        let rewritten = marks.stamp("lh-1", "merges").unwrap();
        marks.remove("lh-1", "merges").unwrap();
        let removed = marks.stamp("lh-1", "merges").unwrap();

        assert!(first.is_some());
        assert_eq!(again, first);
        assert_ne!(rewritten, first);
        assert_eq!(removed, None);
    }

    #[test]
    fn a_mark_keyed_by_a_pane_id_is_named_without_characters_ntfs_reserves() {
        for kind in [
            "awaiting-w1:p1",
            "pane-label-w1:p1",
            "awaiting-<>:\"/\\|?*%\n1",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mailboxes = FileMailboxes::at(dir.path());
            let marks = mailboxes.marks();

            marks.write("", kind, "lead-h").unwrap();

            let files: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(files.len(), 2, "the mark and its lock: {files:?}");
            for file in files {
                let reserved = |c: char| c.is_control() || "<>:\"/\\|?*".contains(c);
                assert!(!file.contains(reserved), "{file}");
            }
            assert_eq!(marks.kinds("").unwrap(), [kind]);
        }
    }

    #[test]
    fn a_mark_keyed_by_a_pane_id_is_named_by_that_id_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let marks = mailboxes.marks();

        marks.write("", "awaiting-w1:p1", "lead-h").unwrap();

        assert_eq!(marks.named("awaiting-").unwrap(), ["w1:p1"]);
        assert!(marks.exists("", "awaiting-w1:p1"));
        let read = marks.read("", "awaiting-w1:p1").unwrap();
        assert_eq!(read.as_deref(), Some("lead-h"));

        let held = marks.hold("", "awaiting-w1:p1", crate::lock::BRIEF);
        held.unwrap().remove().unwrap();

        assert_eq!(marks.named("awaiting-").unwrap(), [""; 0]);
        assert!(!marks.exists("", "awaiting-w1:p1"));
    }

    /// What an earlier version's failed mark for `w2:p8` left on Windows: an
    /// empty `.awaiting-w2` with the lock and staged mark as its streams.
    #[test]
    fn an_empty_stub_an_earlier_version_left_is_no_pane() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".awaiting-w2"), "").unwrap();
        #[cfg(windows)]
        for stream in [".awaiting-w2:p8.lock", ".awaiting-w2:p8.new"] {
            fs::write(dir.path().join(stream), "lead-h").unwrap();
        }
        let mailboxes = FileMailboxes::at(dir.path());
        let marks = mailboxes.marks();

        assert_eq!(marks.named("awaiting-").unwrap(), [""; 0]);

        marks.write("", "awaiting-w2:p8", "lead-h").unwrap();
        assert_eq!(marks.named("awaiting-").unwrap(), ["w2:p8"]);
    }

    #[test]
    #[cfg(unix)]
    fn a_mark_under_an_earlier_version_s_name_is_read_and_renamed_once_held() {
        let dir = tempfile::tempdir().unwrap();
        let earlier = dir.path().join(".awaiting-w1:p1");
        fs::write(&earlier, "lead-h").unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let marks = mailboxes.marks();

        assert!(marks.exists("", "awaiting-w1:p1"));
        let read = marks.read("", "awaiting-w1:p1").unwrap();
        assert_eq!(read.as_deref(), Some("lead-h"));
        assert_eq!(marks.named("awaiting-").unwrap(), ["w1:p1"]);

        let held = marks.hold("", "awaiting-w1:p1", crate::lock::BRIEF);
        let held = held.unwrap();
        assert_eq!(held.read().unwrap().as_deref(), Some("lead-h"));
        assert!(!earlier.exists());
        // One still running after the update marks the pane again.
        fs::write(&earlier, "lead-o").unwrap();
        assert_eq!(marks.named("awaiting-").unwrap(), ["w1:p1"]);
        drop(held);

        let held = marks.hold("", "awaiting-w1:p1", crate::lock::BRIEF);
        let held = held.unwrap();
        assert_eq!(held.read().unwrap().as_deref(), Some("lead-o"));
        held.remove().unwrap();
        assert!(!marks.exists("", "awaiting-w1:p1"));
        assert_eq!(marks.named("awaiting-").unwrap(), [""; 0]);
    }

    #[test]
    fn a_directory_at_a_mailbox_path_is_fixed_by_removing_or_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(mailbox_path(dir.path(), "lh-1")).unwrap();

        let e = FileMailboxes::at(dir.path()).history("lh-1").unwrap_err();

        assert_eq!(
            unreadable_fix("the mailbox", &e),
            "remove or replace the mailbox with a plain file"
        );
    }

    #[test]
    fn a_link_to_a_directory_at_a_mailbox_path_is_fixed_by_removing_or_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let mailbox = mailbox_path(dir.path(), "lh-1");
        fs::create_dir_all(mailbox.parent().unwrap()).unwrap();
        crate::platform::link_dir(target.path(), &mailbox).unwrap();

        let e = FileMailboxes::at(dir.path()).history("lh-1").unwrap_err();

        assert_eq!(
            unreadable_fix("the mailbox", &e),
            "remove or replace the mailbox with a plain file",
            "{e:#}"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ledger::{AgentRecord, MemLedger};

    fn member(name: &str, pane: &str, herd: Option<&str>, retired: bool) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: pane.into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: None,
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: None,
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-11-01T00:00:00Z".into(),
            retired,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: herd.map(Into::into),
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

    fn ledger(members: Vec<AgentRecord>) -> MemLedger {
        MemLedger(
            members.into_iter().map(|m| (m.name.clone(), m)).collect(),
            vec![],
        )
    }

    fn at(time: &str) -> SystemTime {
        humantime::parse_rfc3339(time).unwrap()
    }

    fn from_pane(pane: &str) -> Reporter<'_> {
        Reporter {
            own_pane: Some(pane),
            own_socket: None,
            as_name: None,
            own_lineage: &[],
        }
    }

    fn is_free(path: &Path) -> bool {
        let file = fs::File::options().write(true).open(path).unwrap();
        Lock::try_take(file).unwrap().is_some()
    }

    #[test]
    fn dropping_the_mailbox_lock_frees_it_while_a_spawning_thread_holds_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zpr-1.jsonl");
        let held = lock_mailbox(&path, crate::lock::BRIEF).unwrap();
        assert!(!is_free(&path));
        // A child forked by another test thread holds this copy until it execs.
        let _inherited = held.try_clone().unwrap();
        drop(held);
        assert!(is_free(&path));
    }

    #[test]
    fn a_mailbox_lock_that_times_out_names_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailbox.jsonl");
        let _held = lock_mailbox(&path, crate::lock::BRIEF).unwrap();

        let e = lock_mailbox(&path, Duration::from_millis(50)).unwrap_err();

        let said = format!("{e:#}");
        let by = format!("held past 50ms by pid {}", std::process::id());
        assert!(said.ends_with(&by), "{said}");
    }

    #[test]
    fn adding_lines_to_a_mark_that_stays_locked_names_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let marks = FileMarks { dir: dir.path() };
        let line = ["line".to_string()];
        marks.add_lines("lh-1", "notified", &line).unwrap();
        let path = marks.path("lh-1", "notified");
        let file = fs::File::options().read(true).open(&path).unwrap();
        let _held = Lock::wait_keeping_contents(file, &path, crate::lock::BRIEF).unwrap();

        let e = (marks.add_lines_within("lh-1", "notified", &line, Duration::from_millis(50)))
            .unwrap_err();

        let said = format!("{e:#}");
        let by = format!("held past 50ms by pid {}", std::process::id());
        assert!(said.ends_with(&by), "{said}");
    }

    #[test]
    fn dropping_the_cursor_lock_frees_it_while_a_spawning_thread_holds_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let held = Cursor::Reports.lock(dir.path()).unwrap();
        let path = dir.path().join(".cursor.lock");
        assert!(!is_free(&path));
        let _inherited = held.try_clone().unwrap();
        drop(held);
        assert!(is_free(&path));
    }

    #[test]
    fn a_member_reports_from_its_own_pane_as_a_json_line() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("lh-2", "w1:p2", None, false),
        ]);

        let name = report(
            &ledger,
            &FileMailboxes::at(dir.path()),
            &from_pane("w1:p2"),
            Kind::Done,
            "opened PR #9",
            at("2026-11-01T12:34:56Z"),
        )
        .unwrap();

        assert_eq!(name, "lh-2");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lh-2/mailbox.jsonl")).unwrap(),
            "{\"at\":\"2026-11-01T12:34:56.000000000Z\",\"kind\":\"done\",\"text\":\"opened PR #9\"}\n"
        );
    }

    #[test]
    fn as_names_the_reporter_over_the_pane() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("lh-2", "w1:p2", None, false),
        ]);
        let who = Reporter {
            own_pane: Some("w1:p2"),
            own_socket: None,
            as_name: Some("lh-1"),
            own_lineage: &[],
        };

        let name = report(
            &ledger,
            &FileMailboxes::at(dir.path()),
            &who,
            Kind::Note,
            "hi",
            at("2026-11-01T12:00:00Z"),
        );

        assert_eq!(name.unwrap(), "lh-1");
        assert!(dir.path().join("lh-1/mailbox.jsonl").exists());
        assert!(!has_mailbox(dir.path(), "lh-2"));
    }

    #[test]
    fn strays_retired_entries_and_unknown_names_are_refused_without_writing() {
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("old", "w1:p9", None, true),
        ]);
        let refused = [
            (
                "stray pane",
                Some("w1:p5"),
                None,
                "pane w1:p5 is not a member",
            ),
            (
                "retired pane",
                Some("w1:p9"),
                None,
                "pane w1:p9 is not a member",
            ),
            ("no pane", None, None, "no HERDR_PANE_ID; pass --as <name>"),
            ("retired name", Some("w1:p1"), Some("old"), "old is retired"),
            (
                "unknown name",
                Some("w1:p1"),
                Some("ghost"),
                "ghost is not in the ledger",
            ),
        ];
        for (case, own_pane, as_name, error) in refused {
            let dir = tempfile::tempdir().unwrap();
            let who = Reporter {
                own_pane,
                own_socket: None,
                as_name,
                own_lineage: &[],
            };
            let err = report(
                &ledger,
                &FileMailboxes::at(dir.path()),
                &who,
                Kind::Note,
                "hi",
                at("2026-11-01T12:00:00Z"),
            )
            .unwrap_err();
            assert_eq!(err.to_string(), error, "{case}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{case}");
        }
    }

    fn send(ledger: &MemLedger, dir: &Path, name: &str, kind: Kind, text: &str, time: &str) {
        let who = Reporter {
            own_pane: None,
            own_socket: None,
            as_name: Some(name),
            own_lineage: &[],
        };
        report(ledger, &FileMailboxes::at(dir), &who, kind, text, at(time)).unwrap();
    }

    const UNREAD: Filter = Filter {
        names: &[],
        herd: None,
        all: false,
        since: None,
        tail: None,
    };

    const ALL: Filter = Filter {
        all: true,
        ..UNREAD
    };

    fn tail(n: usize) -> Option<NonZeroUsize> {
        NonZeroUsize::new(n)
    }

    /// lh-1 in herd cards and zpr-2 in herd prs, sending alternately on the hour.
    fn two_herds_mail(dir: &Path) -> MemLedger {
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", Some("cards"), false),
            member("zpr-2", "w1:p2", Some("prs"), false),
        ]);
        for (name, text, time) in [
            ("lh-1", "a", "2026-11-01T09:00:00Z"),
            ("zpr-2", "b", "2026-11-01T10:00:00Z"),
            ("lh-1", "c", "2026-11-01T11:00:00Z"),
            ("zpr-2", "d", "2026-11-01T12:00:00Z"),
        ] {
            send(&ledger, dir, name, Kind::Note, text, time);
        }
        ledger
    }

    #[test]
    fn since_keeps_entries_at_or_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = two_herds_mail(dir.path());
        let since = Filter {
            since: Some(at("2026-11-01T11:00:00Z")),
            ..ALL
        };

        assert_eq!(
            reports(&ledger, dir.path(), &since).unwrap().lines,
            [
                "lh-1 note 2026-11-01 11:00 UTC c",
                "zpr-2 note 2026-11-01 12:00 UTC d",
            ]
        );
    }

    #[test]
    fn tail_keeps_the_last_entries_after_the_other_filters() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = two_herds_mail(dir.path());
        let lines = |filter: Filter| reports(&ledger, dir.path(), &filter).unwrap().lines;

        assert_eq!(
            lines(Filter {
                tail: tail(3),
                ..ALL
            }),
            [
                "zpr-2 note 2026-11-01 10:00 UTC b",
                "lh-1 note 2026-11-01 11:00 UTC c",
                "zpr-2 note 2026-11-01 12:00 UTC d",
            ]
        );
        assert_eq!(
            lines(Filter {
                tail: tail(1),
                since: Some(at("2026-11-01T10:00:00Z")),
                ..ALL
            }),
            ["zpr-2 note 2026-11-01 12:00 UTC d"]
        );
        assert_eq!(
            lines(Filter {
                tail: tail(5),
                since: Some(at("2026-11-01T10:00:00Z")),
                ..ALL
            }),
            [
                "zpr-2 note 2026-11-01 10:00 UTC b",
                "lh-1 note 2026-11-01 11:00 UTC c",
                "zpr-2 note 2026-11-01 12:00 UTC d",
            ]
        );
        assert_eq!(
            lines(Filter {
                tail: tail(1),
                herd: Some("cards"),
                ..ALL
            }),
            ["lh-1 note 2026-11-01 11:00 UTC c"]
        );
    }

    #[test]
    fn tail_counts_entries_and_keeps_their_continuation_lines() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        for (text, time) in [
            ("old", "2026-11-01T09:00:00Z"),
            ("Which store?\n- sqlite\n- json", "2026-11-01T10:00:00Z"),
            ("merged", "2026-11-01T11:00:00Z"),
        ] {
            send(&ledger, dir.path(), "lh-1", Kind::Note, text, time);
        }
        let last_two = Filter {
            tail: tail(2),
            ..ALL
        };

        assert_eq!(
            reports(&ledger, dir.path(), &last_two).unwrap().lines,
            [
                "lh-1 note 2026-11-01 10:00 UTC Which store?",
                "    - sqlite",
                "    - json",
                "lh-1 note 2026-11-01 11:00 UTC merged",
            ]
        );
    }

    #[test]
    fn unread_reports_ignore_since_and_tail_so_none_is_marked_read_unseen() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = two_herds_mail(dir.path());
        let filtered = Filter {
            since: Some(at("2026-11-01T12:00:00Z")),
            tail: tail(1),
            ..UNREAD
        };

        assert_eq!(
            reports(&ledger, dir.path(), &filtered).unwrap().lines.len(),
            4
        );
    }

    #[test]
    fn since_takes_a_date_a_time_or_a_span_back_from_now() {
        let now = at("2026-11-16T15:00:00Z");
        for (value, expected) in [
            ("2026-11-01", "2026-11-01T00:00:00Z"),
            ("2026-11-01T12:00:00Z", "2026-11-01T12:00:00Z"),
            ("2026-11-01T12:00:00+05:00", "2026-11-01T07:00:00Z"),
            ("30m", "2026-11-16T14:30:00Z"),
            ("2h", "2026-11-16T13:00:00Z"),
            ("1d", "2026-11-15T15:00:00Z"),
            ("2026-11-01 12:00 UTC", "2026-11-01T12:00:00Z"),
        ] {
            assert_eq!(parse_since(value, now).unwrap(), at(expected), "{value}");
        }
    }

    #[test]
    fn a_bad_since_names_every_accepted_form() {
        let now = at("2026-11-16T15:00:00Z");
        for value in [
            "yesterday",
            "30",
            "2w",
            "m",
            "-1h",
            "213503982334602d",
            "200000000000000000m",
            "2026-11-01 12:00",
            "2026-11-01 25:00 UTC",
        ] {
            let error = parse_since(value, now).unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "{value:?} is not a date (2026-11-01), RFC 3339 time \
                     (2026-11-01T12:00:00Z), printed time (2026-11-01 12:00 UTC) \
                     or span back from now (30m, 2h, 1d)"
                ),
            );
        }
    }

    #[test]
    fn a_herds_reports_include_its_lock_questions_and_no_other_herds() {
        let dir = tempfile::tempdir().unwrap();
        for herd in ["prs", "cards"] {
            let text = format!("unlock for {herd}?");
            let entry = Entry::new(SystemTime::now(), Body::Question { text });
            super::append(dir.path(), &crate::lfs_lock::mailbox(herd), &entry).unwrap();
        }
        let filter = Filter {
            herd: Some("prs"),
            ..UNREAD
        };

        let read = reports(&ledger(vec![]), dir.path(), &filter).unwrap();

        assert_eq!(read.lines.len(), 1, "{:?}", read.lines);
        assert!(read.lines[0].starts_with("locks+prs question "));
    }

    #[test]
    fn reports_name_who_started_each_member_that_records_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut started = member("lh-1", "w1:p1", None, false);
        started.started_by = Some(crate::ledger::StartedBy {
            person: "p-alice".into(),
            name: "alice".into(),
        });
        let ledger = ledger(vec![started, member("lh-2", "w1:p2", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "PR #9",
            "2026-11-01T10:00:00Z",
        );
        send(
            &ledger,
            dir.path(),
            "lh-2",
            Kind::Note,
            "hi",
            "2026-11-01T11:00:00Z",
        );

        let mut read = reports(&ledger, dir.path(), &UNREAD).unwrap();
        read.name_members(&ledger.entries().unwrap(), &BTreeMap::new());

        assert_eq!(
            read.lines,
            [
                "lh-1 (by alice) done 2026-11-01 10:00 UTC PR #9",
                "lh-2 note 2026-11-01 11:00 UTC hi",
            ]
        );
    }

    #[test]
    fn reports_shows_unread_questions_first_then_by_time_and_marks_them_read() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("lh-2", "w1:p2", None, false),
        ]);
        send(
            &ledger,
            dir.path(),
            "lh-2",
            Kind::Note,
            "starting",
            "2026-11-01T09:00:00Z",
        );
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "PR #9",
            "2026-11-01T10:00:00Z",
        );
        send(
            &ledger,
            dir.path(),
            "lh-2",
            Kind::Question,
            "which DB?",
            "2026-11-01T11:00:00Z",
        );

        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            [
                "lh-2 question 2026-11-01 11:00 UTC which DB?",
                "lh-2 note 2026-11-01 09:00 UTC starting",
                "lh-1 done 2026-11-01 10:00 UTC PR #9",
            ]
        );
        assert!(
            reports(&ledger, dir.path(), &UNREAD)
                .unwrap()
                .lines
                .is_empty()
        );

        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "merged main",
            "2026-11-01T12:00:00Z",
        );
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            ["lh-1 note 2026-11-01 12:00 UTC merged main"]
        );
    }

    #[test]
    fn all_shows_history_and_leaves_the_cursor_alone() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "one",
            "2026-11-01T09:00:00Z",
        );
        reports(&ledger, dir.path(), &UNREAD).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "two",
            "2026-11-01T10:00:00Z",
        );
        let all = Filter {
            all: true,
            ..UNREAD
        };

        assert_eq!(
            reports(&ledger, dir.path(), &all).unwrap().lines,
            [
                "lh-1 note 2026-11-01 09:00 UTC one",
                "lh-1 note 2026-11-01 10:00 UTC two",
            ]
        );
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            ["lh-1 note 2026-11-01 10:00 UTC two"]
        );
    }

    #[test]
    fn names_and_herd_filter_and_leave_the_rest_unread() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = ledger(vec![
            member("lh-1", "w1:p1", Some("cards"), false),
            member("lh-2", "w1:p2", Some("cards"), false),
            member("zpr-3", "w1:p3", Some("prs"), false),
        ]);
        for name in ["lh-1", "lh-2", "zpr-3"] {
            send(
                &ledger,
                dir.path(),
                name,
                Kind::Note,
                "hi",
                "2026-11-01T09:00:00Z",
            );
        }
        ledger.0.get_mut("lh-1").unwrap().retired = true;

        let names = ["lh-1".to_string()];
        let by_name = Filter {
            names: &names,
            ..UNREAD
        };
        assert_eq!(
            reports(&ledger, dir.path(), &by_name).unwrap().lines,
            ["lh-1 note 2026-11-01 09:00 UTC hi"]
        );
        let by_herd = Filter {
            herd: Some("cards"),
            ..UNREAD
        };
        assert_eq!(
            reports(&ledger, dir.path(), &by_herd).unwrap().lines,
            ["lh-2 note 2026-11-01 09:00 UTC hi"]
        );
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            ["zpr-3 note 2026-11-01 09:00 UTC hi"]
        );
    }

    #[test]
    fn further_body_lines_are_indented_beneath_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Question,
            "Which store?\n- sqlite\n- json",
            "2026-11-01T09:00:00Z",
        );

        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            [
                "lh-1 question 2026-11-01 09:00 UTC Which store?",
                "    - sqlite",
                "    - json",
            ]
        );
    }

    #[test]
    fn no_mailbox_yet_reads_as_no_reports() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("reports");
        assert!(
            reports(&MemLedger::default(), &missing, &UNREAD)
                .unwrap()
                .lines
                .is_empty()
        );
        assert!(!missing.exists());
    }

    fn append(path: &Path, bytes: &str) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(bytes.as_bytes()).unwrap();
    }

    #[test]
    fn a_flat_mailbox_from_an_older_release_reads_as_the_start_of_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        std::fs::write(
            flat_mailbox_path(dir.path(), "lh-1"),
            concat!(
                r#"{"at":"2026-11-01T09:00:00Z","kind":"note","text":"read"}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines.len(),
            1
        );
        append(
            &flat_mailbox_path(dir.path(), "lh-1"),
            concat!(
                r#"{"at":"2026-11-01T09:30:00Z","kind":"note","text":"unread"}"#,
                "\n",
            ),
        );

        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "new",
            "2026-11-01T10:00:00Z",
        );

        let read = reports(&ledger, dir.path(), &UNREAD).unwrap();
        assert_eq!(
            read.lines,
            [
                "lh-1 note 2026-11-01 09:30 UTC unread",
                "lh-1 done 2026-11-01 10:00 UTC new",
            ]
        );
        let (history, skipped) = history(dir.path(), "lh-1").unwrap();
        let warnings: Vec<_> = skipped.into_iter().collect();
        let texts: Vec<_> = history
            .iter()
            .filter_map(|e| e.report())
            .map(|r| r.1)
            .collect();
        assert_eq!(texts, ["read", "unread", "new"]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            std::fs::read_to_string(flat_mailbox_path(dir.path(), "lh-1"))
                .unwrap()
                .lines()
                .count(),
            2,
            "the flat mailbox no longer grows"
        );
    }

    fn note(at: &str, text: &str) -> String {
        format!("{{\"at\":\"{at}\",\"kind\":\"note\",\"text\":\"{text}\"}}\n")
    }

    fn unread_texts(ledger: &MemLedger, dir: &Path) -> Vec<String> {
        let read = reports(ledger, dir, &UNREAD).unwrap();
        assert_eq!(read.warnings, Vec::<String>::new());
        read.entries
            .iter()
            .filter_map(|(_, e)| e.report().map(|(_, text)| text.to_string()))
            .collect()
    }

    #[test]
    fn an_older_release_still_appending_to_the_flat_mailbox_has_each_report_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::write(&flat, note("2026-11-01T09:00:00Z", "flat-one")).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-one",
            "2026-11-01T09:10:00Z",
        );
        assert_eq!(unread_texts(&ledger, dir.path()), ["flat-one", "new-one"]);

        let flat_two = note("2026-11-01T09:20:00Z", "flat-two");
        let (torn, rest) = flat_two.split_at(20);
        append(&flat, torn);
        assert_eq!(unread_texts(&ledger, dir.path()), Vec::<String>::new());
        append(&flat, rest);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-two",
            "2026-11-01T09:30:00Z",
        );

        assert_eq!(unread_texts(&ledger, dir.path()), ["flat-two", "new-two"]);
    }

    #[test]
    fn deleting_the_flat_mailbox_leaves_the_new_ones_reports_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::write(&flat, note("2026-11-01T09:00:00Z", "flat-one")).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-one",
            "2026-11-01T09:10:00Z",
        );
        assert_eq!(unread_texts(&ledger, dir.path()), ["flat-one", "new-one"]);

        std::fs::remove_file(&flat).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-two",
            "2026-11-01T09:30:00Z",
        );

        assert_eq!(unread_texts(&ledger, dir.path()), ["new-two"]);
    }

    #[test]
    fn an_unreadable_flat_mailbox_is_a_warning_and_the_new_one_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::create_dir(&flat).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-one",
            "2026-11-01T09:10:00Z",
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:20:00Z",
            stop(0, Tally::Known(0), None),
        );

        let read = reports(&ledger, dir.path(), &UNREAD).unwrap();
        assert_eq!(read.lines, ["lh-1 note 2026-11-01 09:10 UTC new-one"]);
        assert_eq!(read.warnings.len(), 1, "{:?}", read.warnings);
        assert!(
            read.warnings[0].contains(&flat.display().to_string()),
            "{:?}",
            read.warnings
        );
        let (history, skipped) = history(dir.path(), "lh-1").unwrap();
        assert_eq!(history.len(), 2);
        assert!(skipped.bad_lines.is_empty(), "{skipped:?}");
        let unreadable = skipped.unreadable_flat_file.expect("a warning");
        assert!(
            format!("{unreadable:#}").contains(&flat.display().to_string()),
            "{unreadable:#}"
        );
        assert_eq!(read_stops(dir.path(), &["lh-1".to_string()]).len(), 1);
    }

    #[test]
    fn an_unreadable_flat_mailbox_fails_the_reads_that_decide_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::create_dir(&flat).unwrap();
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            stop(0, Tally::Known(0), None),
        );
        let entry = Entry::new(at("2026-11-01T10:00:00Z"), Body::report(Kind::Note, "once"));

        let appended = append_unless(dir.path(), "lh-1", &entry, |_| false);
        let handoff = since_handoff(dir.path(), "lh-1");

        let shown = flat.display().to_string();
        assert!(format!("{:#}", appended.unwrap_err()).contains(&shown));
        assert!(format!("{:#}", handoff.unwrap_err()).contains(&shown));
        assert_eq!(history(dir.path(), "lh-1").unwrap().0.len(), 1);
    }

    #[test]
    fn a_failed_history_says_which_of_the_two_files_could_not_be_read() {
        let file_of = |dir: &Path| {
            let e = history(dir, "lh-1").unwrap_err();
            e.downcast_ref::<Unreadable>().expect("typed").file()
        };
        let lone_flat = tempfile::tempdir().unwrap();
        std::fs::create_dir(flat_mailbox_path(lone_flat.path(), "lh-1")).unwrap();
        assert_eq!(file_of(lone_flat.path()), MailboxFile::Flat);

        let both = tempfile::tempdir().unwrap();
        std::fs::write(
            flat_mailbox_path(both.path(), "lh-1"),
            note("2026-11-01T09:00:00Z", "flat-one"),
        )
        .unwrap();
        std::fs::create_dir_all(mailbox_path(both.path(), "lh-1")).unwrap();
        assert_eq!(file_of(both.path()), MailboxFile::Current);
    }

    #[test]
    fn an_older_reader_beside_a_new_one_has_each_report_delivered_once() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::write(&flat, note("2026-11-01T09:00:00Z", "flat-one")).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-one",
            "2026-11-01T09:10:00Z",
        );
        assert_eq!(unread_texts(&ledger, dir.path()), ["flat-one", "new-one"]);

        // An older release reads only the flat file, under the `<name>` key,
        // and saves back every key it loaded.
        append(&flat, &note("2026-11-01T09:20:00Z", "flat-two"));
        let cursor = dir.path().join(".cursor");
        let mut offsets: BTreeMap<String, usize> =
            serde_json::from_slice(&std::fs::read(&cursor).unwrap()).unwrap();
        offsets.insert(
            "lh-1".into(),
            std::fs::metadata(&flat).unwrap().len() as usize,
        );
        std::fs::write(&cursor, serde_json::to_vec(&offsets).unwrap()).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new-two",
            "2026-11-01T09:30:00Z",
        );

        assert_eq!(unread_texts(&ledger, dir.path()), ["new-two"]);
    }

    fn stop_line(at: &str) -> String {
        format!(
            "{{\"at\":\"{at}\",\"kind\":\"stop\",\"crons\":0,\"background\":{{\"shells\":0,\"subagents\":0,\"other\":0}}}}\n"
        )
    }

    #[test]
    fn the_watch_reads_an_older_release_s_flat_appends_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["lh-1".to_string()];
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::write(&flat, stop_line("2026-11-01T09:00:00Z")).unwrap();
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:10:00Z",
            stop(0, Tally::Known(0), None),
        );
        assert_eq!(read_stops(dir.path(), &names)[0].unread, 0);

        append(&flat, &stop_line("2026-11-01T09:20:00Z"));
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:30:00Z",
            stop(0, Tally::Known(0), None),
        );

        let stops = read_stops(dir.path(), &names);
        let unread: Vec<&str> = stops[0].entries[stops[0].unread..]
            .iter()
            .map(|e| &e.at[..16])
            .collect();
        assert_eq!(unread, ["2026-11-01T09:20", "2026-11-01T09:30"]);
        assert!(read_stops(dir.path(), &names).is_empty());
    }

    #[test]
    fn a_handoff_an_older_release_appends_after_a_newer_stop_reads_as_not_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let flat = flat_mailbox_path(dir.path(), "lh-1");
        std::fs::write(
            &flat,
            r#"{"at":"2026-11-01T08:00:00Z","kind":"start"}"#.to_string() + "\n",
        )
        .unwrap();
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            stop(0, Tally::Known(0), None),
        );
        append(
            &flat,
            &(r#"{"at":"2026-11-01T09:30:00Z","kind":"handoff","text":"bye"}"#.to_string() + "\n"),
        );

        assert_eq!(
            since_handoff(dir.path(), "lh-1").unwrap(),
            SinceHandoff::NotStopped
        );
    }

    fn handed_off_then_started(dir: &Path, resumed: bool) {
        put(
            dir,
            "lh-1",
            "2026-11-01T08:00:00Z",
            Body::Start { resumed: false },
        );
        put(
            dir,
            "lh-1",
            "2026-11-01T09:00:00Z",
            Body::report(Kind::Handoff, "bye"),
        );
        put(
            dir,
            "lh-1",
            "2026-11-01T09:10:00Z",
            stop(0, Tally::Known(0), None),
        );
        put(dir, "lh-1", "2026-11-01T10:00:00Z", Body::Start { resumed });
    }

    #[test]
    fn an_untouched_resumed_start_reads_on_to_the_handoff_and_its_stop() {
        let dir = tempfile::tempdir().unwrap();
        handed_off_then_started(dir.path(), true);
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T10:01:00Z",
            Body::Blocked { reason: None },
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T10:02:00Z",
            Body::report(Kind::Note, "herdr's startup revive: lh-1 revived"),
        );

        assert_eq!(
            since_handoff(dir.path(), "lh-1").unwrap(),
            SinceHandoff::Stopped(match stop(0, Tally::Known(0), None) {
                Body::Stop(stop) => stop,
                _ => unreachable!(),
            })
        );
    }

    #[test]
    fn a_resumed_start_the_member_acted_after_counts_as_a_start() {
        let after = [
            stop(0, Tally::Known(0), None),
            Body::report(Kind::Question, "which base?"),
            Body::SubagentStart(Subagent {
                id: "a1".into(),
                agent_type: "scout".into(),
                description: None,
                session: None,
                meta: None,
            }),
        ];
        for body in after {
            let dir = tempfile::tempdir().unwrap();
            handed_off_then_started(dir.path(), true);
            put(dir.path(), "lh-1", "2026-11-01T10:05:00Z", body.clone());

            assert_eq!(
                since_handoff(dir.path(), "lh-1").unwrap(),
                SinceHandoff::None,
                "{body:?}"
            );
        }
    }

    #[test]
    fn consecutive_untouched_resumed_starts_read_on_to_the_handoff_and_its_stop() {
        let dir = tempfile::tempdir().unwrap();
        handed_off_then_started(dir.path(), true);
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T11:00:00Z",
            Body::Start { resumed: true },
        );

        assert_eq!(
            since_handoff(dir.path(), "lh-1").unwrap(),
            SinceHandoff::Stopped(match stop(0, Tally::Known(0), None) {
                Body::Stop(stop) => stop,
                _ => unreachable!(),
            })
        );
    }

    #[test]
    fn a_stop_between_two_resumed_starts_makes_the_first_count() {
        let dir = tempfile::tempdir().unwrap();
        handed_off_then_started(dir.path(), true);
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T10:30:00Z",
            stop(0, Tally::Known(0), None),
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T11:00:00Z",
            Body::Start { resumed: true },
        );

        assert_eq!(
            since_handoff(dir.path(), "lh-1").unwrap(),
            SinceHandoff::None
        );
    }

    #[test]
    fn a_resumed_start_after_a_handoff_with_no_stop_between_hides_it() {
        let dir = tempfile::tempdir().unwrap();
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            Body::report(Kind::Handoff, "bye"),
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T10:00:00Z",
            Body::Start { resumed: true },
        );

        assert_eq!(
            since_handoff(dir.path(), "lh-1").unwrap(),
            SinceHandoff::None
        );
    }

    #[test]
    fn a_plain_start_after_a_handoff_hides_it() {
        let dir = tempfile::tempdir().unwrap();
        handed_off_then_started(dir.path(), false);

        assert_eq!(
            since_handoff(dir.path(), "lh-1").unwrap(),
            SinceHandoff::None
        );
    }

    #[test]
    fn a_mailbox_append_refuses_a_symlink_and_writes_nothing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        fs::create_dir(dir.path().join("lh-1")).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("lh-1/mailbox.jsonl")).unwrap();
        let entry = Entry::new(at("2026-11-01T10:00:00Z"), Body::report(Kind::Note, "hi"));

        let err = FileMailboxes::at(dir.path())
            .append("lh-1", &entry)
            .unwrap_err();

        assert!(format!("{err:#}").contains("lh-1/mailbox.jsonl"), "{err:#}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn a_mailbox_append_refuses_a_hard_link_and_leaves_it_whole() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        fs::create_dir(dir.path().join("lh-1")).unwrap();
        let mailbox = dir.path().join("lh-1/mailbox.jsonl");
        fs::hard_link(&target, &mailbox).unwrap();
        let entry = Entry::new(at("2026-11-01T10:00:00Z"), Body::report(Kind::Note, "hi"));

        let err = FileMailboxes::at(dir.path())
            .append("lh-1", &entry)
            .unwrap_err();

        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("{}: isn't a plain file", mailbox.display())),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn a_mark_append_refuses_a_symlink_and_writes_nothing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("watch-lead.fired")).unwrap();

        let err = FileMailboxes::at(dir.path())
            .marks()
            .append("watch-lead", "fired", "resumed\n")
            .unwrap_err();

        assert!(format!("{err:#}").contains("watch-lead.fired"), "{err:#}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn a_file_removed_as_it_is_opened_is_refused_as_missing_not_as_not_plain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch-lead.fired");
        fs::write(&path, "resumed\n").unwrap();
        let file = fs::File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();

        let err = refuse_unless_plain(file).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
        assert_eq!(err.to_string(), "was removed as it was opened");
    }

    #[test]
    fn a_mark_append_refuses_a_hard_link_and_leaves_it_whole() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        let mark = dir.path().join("watch-lead.fired");
        fs::hard_link(&target, &mark).unwrap();

        let err = FileMailboxes::at(dir.path())
            .marks()
            .append("watch-lead", "fired", "resumed\n")
            .unwrap_err();

        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("{}: isn't a plain file", mark.display())),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn a_mark_append_refuses_a_fifo_without_blocking() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch-lead.fired");
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // A reader, so opening the FIFO for writing would succeed and only the check refuses it.
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();

        let err = FileMailboxes::at(dir.path())
            .marks()
            .append("watch-lead", "fired", "resumed\n")
            .unwrap_err();

        assert!(format!("{err:#}").contains("isn't a plain file"), "{err:#}");
    }

    #[test]
    fn a_mark_append_refuses_a_fifo_with_no_reader_as_not_plain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watch-lead.fired");
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        let err = FileMailboxes::at(dir.path())
            .marks()
            .append("watch-lead", "fired", "resumed\n")
            .unwrap_err();

        assert!(refused_as_not_plain(&err), "{err:#}");
    }

    #[test]
    fn adding_lines_to_a_mark_refuses_a_symlink_and_writes_nothing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("lh-1.notified")).unwrap();

        let err = FileMailboxes::at(dir.path())
            .marks()
            .add_lines("lh-1", "notified", &["merged".to_string()])
            .unwrap_err();

        assert!(format!("{err:#}").contains("lh-1.notified"), "{err:#}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn adding_lines_to_a_mark_refuses_a_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lh-1.notified");
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        let reports = dir.path().to_path_buf();
        let added = within_a_second(move || {
            FileMailboxes::at(&reports)
                .marks()
                .add_lines("lh-1", "notified", &["merged".to_string()])
                .map_err(|e| format!("{e:#}"))
        });

        let err = added.unwrap_err();
        assert!(err.contains("isn't a plain file"), "{err}");
    }

    /// `f`'s result, failing the test rather than hanging when `f` blocks.
    fn within_a_second<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(f()));
        receive
            .recv_timeout(Duration::from_secs(1))
            .expect("blocked on the FIFO")
    }

    const UNDER_UMASK_022: &str = "LOOPHERD_TEST_UNDER_UMASK_022";

    #[test]
    fn every_way_of_making_a_mark_leaves_it_and_its_siblings_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        if std::env::var_os(UNDER_UMASK_022).is_none() {
            // Under the runner's umask 077 a path that drops MARK_MODE still makes 0600.
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "report::tests::every_way_of_making_a_mark_leaves_it_and_its_siblings_owner_only",
                ])
                .env(UNDER_UMASK_022, "1");
            // SAFETY: umask is async-signal-safe and touches only the child.
            unsafe {
                child.pre_exec(|| {
                    libc::umask(0o022);
                    Ok(())
                });
            }
            let out = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = FileMailboxes::at(dir.path());
        let marks = mailboxes.marks();

        marks.create_new("lh-1", "created").unwrap();
        marks.write("lh-1", "written", "text").unwrap();
        marks.append("lh-1", "appended", "text\n").unwrap();
        marks
            .add_lines("lh-1", "added", &["line".to_string()])
            .unwrap();
        marks
            .hold("lh-1", "touched", Duration::from_secs(1))
            .unwrap()
            .touch()
            .unwrap();

        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "lh-1.added",
                "lh-1.added.holder.lock",
                "lh-1.appended",
                "lh-1.created",
                "lh-1.touched",
                "lh-1.touched.lock",
                "lh-1.written",
                "lh-1.written.lock",
            ]
        );
        for name in names {
            let mode = fs::metadata(dir.path().join(&name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }

    #[test]
    fn a_mark_append_adds_to_the_text_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let marks = FileMailboxes::at(dir.path());
        let marks = marks.marks();

        marks.append("watch-lead", "fired", "one\n").unwrap();
        marks.append("watch-lead", "fired", "two\n").unwrap();

        assert_eq!(
            marks.read("watch-lead", "fired").unwrap().as_deref(),
            Some("one\ntwo\n")
        );
    }

    #[test]
    fn append_unless_sees_an_entry_only_the_flat_mailbox_holds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            flat_mailbox_path(dir.path(), "lh-1"),
            note("2026-11-01T09:00:00Z", "once"),
        )
        .unwrap();
        let entry = Entry::new(at("2026-11-01T10:00:00Z"), Body::report(Kind::Note, "once"));
        let has_once = |entries: &[Entry]| {
            entries
                .iter()
                .any(|e| e.report() == Some((Kind::Note, "once")))
        };

        assert!(!append_unless(dir.path(), "lh-1", &entry, has_once).unwrap());
        assert_eq!(history(dir.path(), "lh-1").unwrap().0.len(), 1);
    }

    #[test]
    fn a_handoff_only_the_flat_mailbox_holds_is_found_with_the_stop_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let stop = r#"{"at":"2026-11-01T10:00:00Z","kind":"stop","session":"s1","crons":0,"background":{"shells":0,"subagents":0,"other":0}}"#;
        std::fs::write(
            flat_mailbox_path(dir.path(), "lh-1"),
            format!(
                "{}{}{stop}\n",
                r#"{"at":"2026-11-01T08:00:00Z","kind":"start"}"#.to_string() + "\n",
                r#"{"at":"2026-11-01T09:00:00Z","kind":"handoff","text":"bye"}"#.to_string() + "\n",
            ),
        )
        .unwrap();

        match since_handoff(dir.path(), "lh-1").unwrap() {
            SinceHandoff::Stopped(stop) => assert_eq!(stop.session.as_deref(), Some("s1")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_torn_line_does_not_swallow_the_next_report() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "one",
            "2026-11-01T09:00:00Z",
        );
        append(
            &mailbox_path(dir.path(), "lh-1"),
            "{\"at\":\"2026-11-01T09:30",
        );
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "two",
            "2026-11-01T10:00:00Z",
        );

        let read = reports(&ledger, dir.path(), &UNREAD).unwrap();

        assert_eq!(
            read.lines,
            [
                "lh-1 note 2026-11-01 09:00 UTC one",
                "lh-1 done 2026-11-01 10:00 UTC two",
            ]
        );
        assert_eq!(read.warnings.len(), 1);
    }

    #[test]
    fn a_bad_line_is_skipped_with_a_warning_and_the_cursor_still_advances() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("lh-2", "w1:p2", None, false),
        ]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "one",
            "2026-11-01T09:00:00Z",
        );
        append(&mailbox_path(dir.path(), "lh-1"), "not json\n");
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "two",
            "2026-11-01T10:00:00Z",
        );
        send(
            &ledger,
            dir.path(),
            "lh-2",
            Kind::Note,
            "hi",
            "2026-11-01T11:00:00Z",
        );
        let all = Filter {
            all: true,
            ..UNREAD
        };

        let read = reports(&ledger, dir.path(), &UNREAD).unwrap();
        assert_eq!(
            read.lines,
            [
                "lh-1 note 2026-11-01 09:00 UTC one",
                "lh-1 note 2026-11-01 10:00 UTC two",
                "lh-2 note 2026-11-01 11:00 UTC hi",
            ]
        );
        assert_eq!(read.warnings.len(), 1);
        assert!(
            read.warnings[0].contains("lh-1/mailbox.jsonl"),
            "{:?}",
            read.warnings
        );

        let again = reports(&ledger, dir.path(), &UNREAD).unwrap();
        assert!(again.lines.is_empty());
        assert!(again.warnings.is_empty());
        assert_eq!(reports(&ledger, dir.path(), &all).unwrap().lines.len(), 3);
    }

    #[test]
    fn a_file_shorter_than_the_cursor_was_replaced_and_is_read_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "a long first report",
            "2026-11-01T09:00:00Z",
        );
        reports(&ledger, dir.path(), &UNREAD).unwrap();
        std::fs::remove_file(mailbox_path(dir.path(), "lh-1")).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "new",
            "2026-11-01T10:00:00Z",
        );

        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            ["lh-1 note 2026-11-01 10:00 UTC new"]
        );
    }

    #[test]
    fn a_replaced_file_shorter_than_the_reports_cursor_gives_its_done_once() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "a long first report, longer than the done after it",
            "2026-11-01T09:00:00Z",
        );
        reports(&ledger, dir.path(), &UNREAD).unwrap();
        std::fs::remove_file(mailbox_path(dir.path(), "lh-1")).unwrap();
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "x",
            "2026-11-01T10:00:00Z",
        );
        let names = ["lh-1".to_string()];
        let read = || {
            let (read, pending) = unread_dones(dir.path(), &names).unwrap();
            pending.save().unwrap();
            read.lines
        };

        assert_eq!(read(), ["lh-1 done 2026-11-01 10:00 UTC x"]);
        assert!(read().is_empty(), "gave the done twice");
    }

    #[test]
    fn concurrent_readers_print_each_report_once() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let sent = 200;
        let printed = std::thread::scope(|s| {
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        let mut printed = 0;
                        for _ in 0..sent {
                            printed += reports(&ledger, dir.path(), &UNREAD).unwrap().lines.len();
                        }
                        printed
                    })
                })
                .collect();
            for n in 0..sent {
                send(
                    &ledger,
                    dir.path(),
                    "lh-1",
                    Kind::Note,
                    &n.to_string(),
                    "2026-11-01T09:00:00Z",
                );
            }
            readers
                .into_iter()
                .map(|r| r.join().unwrap())
                .sum::<usize>()
        });
        let rest = reports(&ledger, dir.path(), &UNREAD).unwrap().lines.len();

        assert_eq!(printed + rest, sent);
    }

    #[test]
    fn a_read_with_nothing_new_leaves_the_cursor_file_alone() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "one",
            "2026-11-01T09:00:00Z",
        );
        reports(&ledger, dir.path(), &UNREAD).unwrap();
        let inode = || std::fs::metadata(dir.path().join(".cursor")).unwrap().ino();
        let before = inode();

        assert!(
            reports(&ledger, dir.path(), &UNREAD)
                .unwrap()
                .lines
                .is_empty()
        );

        assert_eq!(inode(), before);
    }

    #[test]
    fn a_stop_line_without_a_session_still_parses() {
        let entry: Entry = serde_json::from_str(
            r#"{"at":"2026-11-02T09:00:00.000000000Z","kind":"stop","background":"unknown","crons":0}"#,
        )
        .unwrap();
        let Body::Stop(stop) = entry.body else {
            panic!("not a stop")
        };
        assert_eq!(stop.session, None);
    }

    fn stop(shells: u32, crons: Tally<u32>, error: Option<&str>) -> Body {
        Body::Stop(Stop {
            session: None,
            background: Tally::Known(Background {
                shells,
                ..Background::default()
            }),
            crons,
            error: error.map(Into::into),
            context: None,
            limit: None,
            window: None,
        })
    }

    fn put(dir: &Path, name: &str, time: &str, body: Body) {
        super::append(dir, name, &Entry::new(at(time), body)).unwrap();
    }

    #[test]
    fn reports_skips_stop_and_start_entries_and_all_shows_the_timeline_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("lh-2", "w1:p2", None, false),
        ]);
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            Body::Start { resumed: false },
        );
        put(
            dir.path(),
            "lh-2",
            "2026-11-01T09:01:00Z",
            Body::Start { resumed: false },
        );
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "hi",
            "2026-11-01T09:02:00Z",
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:03:00Z",
            stop(1, Tally::Known(0), None),
        );
        send(
            &ledger,
            dir.path(),
            "lh-2",
            Kind::Question,
            "which?",
            "2026-11-01T09:04:00Z",
        );

        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            [
                "lh-2 question 2026-11-01 09:04 UTC which?",
                "lh-1 note 2026-11-01 09:02 UTC hi",
            ]
        );
        let all = Filter {
            all: true,
            ..UNREAD
        };
        assert_eq!(
            reports(&ledger, dir.path(), &all).unwrap().lines,
            [
                "lh-1 start 2026-11-01 09:00 UTC",
                "lh-2 start 2026-11-01 09:01 UTC",
                "lh-1 note 2026-11-01 09:02 UTC hi",
                "lh-1 stop 2026-11-01 09:03 UTC paused: 1 shell",
                "lh-2 question 2026-11-01 09:04 UTC which?",
            ]
        );
    }

    #[test]
    fn all_shows_a_stops_context_use_in_whole_thousands_rounded_down_when_it_was_measured() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let measured = Stop {
            context: Some(120_400),
            limit: Some(150_000),
            ..finished_stop()
        };
        let nearly_full = Stop {
            context: Some(149_600),
            ..measured.clone()
        };
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            Body::Stop(measured),
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:01:00Z",
            Body::Stop(finished_stop()),
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:02:00Z",
            Body::Stop(nearly_full),
        );
        let all = Filter {
            all: true,
            ..UNREAD
        };
        assert_eq!(
            reports(&ledger, dir.path(), &all).unwrap().lines,
            [
                "lh-1 stop 2026-11-01 09:00 UTC finished 120k/150k",
                "lh-1 stop 2026-11-01 09:01 UTC finished",
                "lh-1 stop 2026-11-01 09:02 UTC finished 149k/150k",
            ]
        );
    }

    #[test]
    fn all_shows_a_subagents_start_and_stop_with_its_type_and_any_description() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let reviewer = |description: Option<&str>| Subagent {
            id: "a1f".into(),
            agent_type: "reviewer".into(),
            description: description.map(str::to_string),
            session: Some("s1".into()),
            meta: None,
        };
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            Body::SubagentStart(reviewer(None)),
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:04:00Z",
            Body::SubagentStop(reviewer(Some("Review PR 325 round 1"))),
        );
        let all = Filter {
            all: true,
            ..UNREAD
        };
        assert_eq!(
            reports(&ledger, dir.path(), &all).unwrap().lines,
            [
                "lh-1 subagent-start 2026-11-01 09:00 UTC reviewer",
                "lh-1 subagent-stop 2026-11-01 09:04 UTC reviewer  Review PR 325 round 1",
            ]
        );
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            [] as [&str; 0]
        );
    }

    #[test]
    fn all_shows_an_answered_lead_and_plain_reports_shows_only_its_gate_request() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lead-h", "w1:p1", None, false)]);
        put(
            dir.path(),
            "lead-h",
            "2026-11-01T09:00:00Z",
            Body::report(Kind::Gate, "Gate request: #9"),
        );
        put(
            dir.path(),
            "lead-h",
            "2026-11-01T09:20:00Z",
            Body::Answered {},
        );

        assert_eq!(
            reports(&ledger, dir.path(), &ALL).unwrap().lines,
            [
                "lead-h gate 2026-11-01 09:00 UTC Gate request: #9",
                "lead-h answered 2026-11-01 09:20 UTC",
            ]
        );
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            ["lead-h gate 2026-11-01 09:00 UTC Gate request: #9"]
        );
    }

    #[test]
    fn a_stop_after_the_last_report_does_not_count_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "PR",
            "2026-11-01T09:00:00Z",
        );
        reports(&ledger, dir.path(), &UNREAD).unwrap();
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:01:00Z",
            stop(0, Tally::Known(0), None),
        );

        let read = reports(&ledger, dir.path(), &UNREAD).unwrap();

        assert!(read.lines.is_empty());
    }

    fn read_stops(dir: &Path, names: &[String]) -> Vec<Mailbox> {
        let (stops, pending) = unread_wakes(dir, names).unwrap();
        pending.save().unwrap();
        stops
    }

    #[test]
    fn unsaved_reads_leave_the_cursor_and_a_concurrent_readers_move_stands() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![member("lh-1", "w1:p1", None, false)]);
        let names = ["lh-1".to_string()];
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            stop(0, Tally::Known(0), None),
        );
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "hi",
            "2026-11-01T09:01:00Z",
        );

        let (stops, _unsaved) = unread_wakes(dir.path(), &names).unwrap();
        assert_eq!(stops.len(), 1);
        let (_, pending) = FileMailboxes::at(dir.path())
            .peek_reports(&ledger, &UNREAD)
            .unwrap();
        drop(pending);
        assert_eq!(read_stops(dir.path(), &names).len(), 1);

        let (read, stale) = FileMailboxes::at(dir.path())
            .peek_reports(&ledger, &UNREAD)
            .unwrap();
        assert_eq!(read.lines.len(), 1);
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "more",
            "2026-11-01T09:02:00Z",
        );
        reports(&ledger, dir.path(), &UNREAD).unwrap();
        stale.save().unwrap();
        assert!(
            reports(&ledger, dir.path(), &UNREAD)
                .unwrap()
                .lines
                .is_empty()
        );
    }

    #[test]
    fn the_watch_cursor_reads_stops_apart_from_the_reports_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger(vec![
            member("lh-1", "w1:p1", None, false),
            member("lh-2", "w1:p2", None, false),
        ]);
        let names = ["lh-1".to_string(), "lh-2".to_string()];
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:00:00Z",
            Body::Start { resumed: false },
        );
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Done,
            "PR",
            "2026-11-01T09:01:00Z",
        );
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:02:00Z",
            stop(1, Tally::Known(0), None),
        );
        put(
            dir.path(),
            "lh-2",
            "2026-11-01T09:03:00Z",
            stop(0, Tally::Known(0), Some("rate_limit")),
        );

        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines.len(),
            1
        );
        let read = read_stops(dir.path(), &names);
        let unread: Vec<(&str, usize, usize)> = read
            .iter()
            .map(|m| (m.name.as_str(), m.entries.len(), m.unread))
            .collect();
        assert_eq!(unread, [("lh-1", 3, 0), ("lh-2", 1, 0)]);

        assert!(read_stops(dir.path(), &names).is_empty());
        put(
            dir.path(),
            "lh-1",
            "2026-11-01T09:04:00Z",
            stop(0, Tally::Known(0), None),
        );
        send(
            &ledger,
            dir.path(),
            "lh-2",
            Kind::Note,
            "no stop",
            "2026-11-01T09:04:30Z",
        );
        let read = read_stops(dir.path(), &names);
        assert_eq!(read.len(), 1);
        let lh1 = &read[0];
        assert_eq!(
            (lh1.name.as_str(), lh1.entries.len(), lh1.unread),
            ("lh-1", 4, 3)
        );
        assert_eq!(lh1.entries[0].body, Body::Start { resumed: false });
        send(
            &ledger,
            dir.path(),
            "lh-1",
            Kind::Note,
            "more",
            "2026-11-01T09:05:00Z",
        );
        assert_eq!(
            reports(&ledger, dir.path(), &UNREAD).unwrap().lines,
            [
                "lh-2 note 2026-11-01 09:04 UTC no stop",
                "lh-1 note 2026-11-01 09:05 UTC more"
            ]
        );
    }

    #[test]
    fn a_stop_says_what_is_pending_unknown_or_failed() {
        let unknown = Tally::Unknown(Unknown::Unknown);
        let cases = [
            (stop(0, Tally::Known(0), None), "finished"),
            (stop(2, Tally::Known(1), None), "paused: 2 shells, 1 cron"),
            (stop(0, unknown, None), "crons unknown"),
            (stop(1, unknown, None), "paused: 1 shell; crons unknown"),
            (
                Body::Stop(Stop {
                    session: None,
                    background: Tally::Unknown(Unknown::Unknown),
                    crons: unknown,
                    error: Some("rate_limit".into()),
                    context: None,
                    window: None,
                    limit: None,
                }),
                "error rate_limit; background and crons unknown",
            ),
        ];
        for (body, want) in cases {
            let Body::Stop(stop) = body else {
                unreachable!()
            };
            assert_eq!(describe(&stop), want);
        }
    }

    #[test]
    fn pending_names_what_may_still_wake_claude() {
        let unknown = Tally::Unknown(Unknown::Unknown);
        let cases = [
            (stop(0, Tally::Known(0), None), None),
            (stop(0, Tally::Known(0), Some("rate_limit")), None),
            (stop(1, Tally::Known(1), None), Some("1 shell, 1 cron")),
            (stop(1, unknown, None), Some("1 shell; crons unknown")),
            (
                Body::Stop(Stop {
                    session: None,
                    background: Tally::Unknown(Unknown::Unknown),
                    crons: Tally::Known(0),
                    error: None,
                    window: None,
                    context: None,
                    limit: None,
                }),
                Some("background unknown"),
            ),
        ];
        for (body, want) in cases {
            let Body::Stop(stop) = body else {
                unreachable!()
            };
            assert_eq!(stop.pending().as_deref(), want);
        }
    }

    #[test]
    fn a_stop_entry_round_trips_through_its_json_line() {
        let entry = Entry::new(
            at("2026-11-01T09:00:00Z"),
            Body::Stop(Stop {
                session: None,
                background: Tally::Known(Background {
                    shells: 1,
                    subagents: 2,
                    other: 3,
                }),
                crons: Tally::Unknown(Unknown::Unknown),
                window: None,
                error: None,
                context: None,
                limit: None,
            }),
        );
        let line = serde_json::to_string(&entry).unwrap();
        assert_eq!(
            line,
            "{\"at\":\"2026-11-01T09:00:00.000000000Z\",\"kind\":\"stop\",\
             \"background\":{\"shells\":1,\"subagents\":2,\"other\":3},\"crons\":\"unknown\"}"
        );
        assert_eq!(serde_json::from_str::<Entry>(&line).unwrap(), entry);
    }

    #[test]
    fn a_stops_context_use_round_trips_and_an_old_stop_reads_without_it() {
        let entry = Entry::new(
            at("2026-11-01T09:00:00Z"),
            Body::Stop(Stop {
                context: Some(120_000),
                limit: Some(150_000),
                ..finished_stop()
            }),
        );
        let line = serde_json::to_string(&entry).unwrap();
        assert_eq!(
            line,
            "{\"at\":\"2026-11-01T09:00:00.000000000Z\",\"kind\":\"stop\",\
             \"background\":{\"shells\":0,\"subagents\":0,\"other\":0},\"crons\":0,\
             \"context\":120000,\"limit\":150000}"
        );
        assert_eq!(serde_json::from_str::<Entry>(&line).unwrap(), entry);

        let old: Entry = serde_json::from_str(
            r#"{"at":"2026-11-01T09:00:00.000000000Z","kind":"stop","background":{"shells":0,"subagents":0,"other":0},"crons":0}"#,
        )
        .unwrap();
        let Body::Stop(old) = old.body else {
            panic!("not a stop")
        };
        assert_eq!((old.context, old.limit), (None, None));
    }

    fn finished_stop() -> Stop {
        Stop {
            background: Tally::Known(Background::default()),
            crons: Tally::Known(0),
            window: None,
            error: None,
            session: None,
            context: None,
            limit: None,
        }
    }

    #[test]
    fn a_report_goes_to_the_exact_socket_match_over_a_socketless_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut live = member("zzz-live", "w1:p3", None, false);
        live.socket = Some("/run/live.sock".into());
        let ledger = ledger(vec![member("aaa-old", "w1:p3", None, false), live]);
        let who = Reporter {
            own_pane: Some("w1:p3"),
            own_socket: Some(Path::new("/run/live.sock")),
            as_name: None,
            own_lineage: &[],
        };
        let name = report(
            &ledger,
            &FileMailboxes::at(dir.path()),
            &who,
            Kind::Note,
            "hi",
            at("2026-11-01T09:00:00Z"),
        );
        assert_eq!(name.unwrap(), "zzz-live");
    }

    #[test]
    fn a_report_skips_a_member_hosted_elsewhere_in_the_same_pane_and_socket() {
        let dir = tempfile::tempdir().unwrap();
        let on_herdr = |mut m: AgentRecord| {
            m.socket = Some("/run/herdr.sock".into());
            m
        };
        let mut away = on_herdr(member("aaa-away", "w1:p3", None, false));
        away.host = Some("laptop".into());
        let ledger = ledger(vec![
            away,
            on_herdr(member("zzz-here", "w1:p3", None, false)),
        ]);
        let who = Reporter {
            own_pane: Some("w1:p3"),
            own_socket: Some(Path::new("/run/herdr.sock")),
            as_name: None,
            own_lineage: &[],
        };
        let name = report(
            &ledger,
            &FileMailboxes::at(dir.path()),
            &who,
            Kind::Note,
            "hi",
            at("2026-11-01T09:00:00Z"),
        );
        assert_eq!(name.unwrap(), "zzz-here");
    }

    #[cfg(unix)]
    #[test]
    fn a_report_finds_the_member_recorded_on_another_spelling_of_this_herdrs_socket() {
        let run = tempfile::tempdir().unwrap();
        let socket = run.path().join("herdr.sock");
        fs::write(&socket, "").unwrap();
        std::os::unix::fs::symlink(run.path(), run.path().join("link")).unwrap();
        let mut lh_1 = member("lh-1", "w1:p3", None, false);
        lh_1.socket = Some(run.path().join("link/herdr.sock"));
        let ledger = ledger(vec![member("aaa-socketless", "w1:p3", None, false), lh_1]);
        let who = Reporter {
            own_pane: Some("w1:p3"),
            own_socket: Some(&socket),
            as_name: None,
            own_lineage: &[],
        };

        assert_eq!(reporter(&ledger, &who).unwrap(), "lh-1");
    }
}
