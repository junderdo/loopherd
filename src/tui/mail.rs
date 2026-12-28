//! The members' mailboxes as the view reads them: through `Mailboxes::history`,
//! with no cursor and no lock, so the view never consumes a report that
//! `loopherd reports` or the watch would print.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use crate::context::Turn;
use crate::herd_view::{Member, View, followed_key};
use crate::herdr::{AgentStatus, Herdr};
use crate::pane_event::{block_reason, retracted};
use crate::report::{
    Body, Entry, MailboxFile, Mailboxes, Unreadable, current_run, local, unreadable_fix,
};

/// Each map is by [`Member::key`].
#[derive(Debug, Clone, Default)]
pub struct Mail {
    boxes: BTreeMap<String, Vec<Entry>>,
    /// Why each blocked member is blocked, as far as the read could tell.
    blocks: BTreeMap<String, Why>,
    /// The context use and limit of each member whose transcript has a turn
    /// newer than what its mailbox says.
    turns: BTreeMap<String, (u64, u64)>,
    /// [`Transcripts::due`](super::transcripts::Transcripts::due) after the read.
    pub due: Option<Instant>,
    /// A line per mailbox that is missing, unreadable or has bad lines; an
    /// unreadable one names the file and its fix.
    pub warnings: Vec<String>,
}

impl Mail {
    /// The mailboxes of `view`'s members. Retired ones, listed only with
    /// `all`, are read for the detail pane and never warned about. A warning
    /// names a file under `local_dir`, the mailboxes' directory on this machine.
    pub fn read(mailboxes: &dyn Mailboxes, local_dir: &Path, view: &View) -> Mail {
        let mut mail = Mail::default();
        for member in view.retired.iter().flatten() {
            if let Ok((entries, _)) = mailboxes.history(&member.name) {
                mail.boxes.insert(member.name.clone(), entries);
            }
        }
        for member in active(view) {
            let name = &member.name;
            if !mailboxes.has(name) {
                mail.warnings.push(format!("warning: {name}: no mailbox"));
                continue;
            }
            match mailboxes.history(name) {
                Ok((entries, skipped)) => {
                    if let Some(e) = &skipped.unreadable_flat_file {
                        let flat = local::flat_mailbox(local_dir, name);
                        mail.warnings.push(unreadable(name, &flat, e));
                    }
                    let bad = skipped.bad_lines;
                    let lines = if bad.len() == 1 { "line" } else { "lines" };
                    if !bad.is_empty() {
                        mail.warnings.push(format!(
                            "warning: {name}: {} bad {lines} in its mailbox",
                            bad.len()
                        ));
                    }
                    if member.status == AgentStatus::Blocked
                        && let Some(reason) = block_reason(mailboxes, name, &entries)
                    {
                        mail.blocks
                            .insert(name.clone(), Why::Reason(reason.to_string()));
                    }
                    mail.boxes.insert(name.clone(), entries);
                }
                Err(e) => {
                    let file = e
                        .downcast_ref::<Unreadable>()
                        .map_or(MailboxFile::Current, Unreadable::file);
                    let path = local::file(local_dir, name, file);
                    mail.warnings.push(unreadable(name, &path, &e));
                }
            }
        }
        mail
    }

    /// Adds `more`, the followed herds', read by name alone.
    pub fn add_followed(&mut self, more: Mail) {
        let boxes = more.boxes.into_iter();
        self.boxes
            .extend(boxes.map(|(name, entries)| (followed_key(&name), entries)));
        let blocks = more.blocks.into_iter();
        self.blocks
            .extend(blocks.map(|(name, why)| (followed_key(&name), why)));
    }

    /// Reads the last lines of each blocked member's pane that has no
    /// recorded reason, once per read rather than every frame.
    pub fn read_tails(&mut self, herdr: &dyn Herdr, view: &View) {
        for member in active(view).filter(|m| m.status == AgentStatus::Blocked) {
            if self.blocks.contains_key(&member.name) {
                continue;
            }
            // Read more than shown: a dialog pads the pane's bottom with blank lines.
            let Ok(text) = herdr.recent_text(&member.pane, TAIL_LINES * 8) else {
                continue;
            };
            let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            let tail = lines.split_off(lines.len().saturating_sub(TAIL_LINES));
            if !tail.is_empty() {
                self.blocks.insert(member.name.clone(), Why::Tail(tail));
            }
        }
    }

    /// Takes each member's last turn in its live transcript, unless a stop
    /// that measured its context or a fresh `start` came after it. `limit`
    /// gives the member's under the turn's model.
    pub fn read_turns(
        &mut self,
        turns: BTreeMap<String, Turn>,
        limit: &mut dyn FnMut(&str, Option<&str>) -> u64,
    ) {
        for (name, turn) in turns {
            let overtaken_at = self
                .session_edge(&name)
                .and_then(|entry| match &entry.body {
                    Body::Stop(stop) => stop.context.zip(stop.limit).map(|_| &entry.at),
                    Body::Start { resumed } => (!resumed).then_some(&entry.at),
                    _ => None,
                });
            let newest =
                overtaken_at.is_none_or(|at| turn.at > humantime::parse_rfc3339_weak(at).ok());
            if newest {
                let limit = limit(&name, turn.model.as_deref());
                self.turns.insert(name, (turn.tokens, limit));
            }
        }
    }

    pub fn why_blocked(&self, name: &str) -> Option<&Why> {
        self.blocks.get(name)
    }

    /// Its newest report and its newest stop.
    pub fn latest(&self, name: &str) -> (Option<&Entry>, Option<&Entry>) {
        let entries = self.boxes.get(name).map_or(&[][..], Vec::as_slice);
        let newest = |is: fn(&Entry) -> bool| entries.iter().rev().find(|e| is(e));
        (
            newest(|e| e.report().is_some()),
            newest(|e| matches!(e.body, Body::Stop(_))),
        )
    }

    /// The PR first linked (`…/pull/<n>`) in its current run's newest `done` that
    /// links one: a re-review's `done` often links none. A lead holds none,
    /// since its `done` quotes its workers' PRs.
    pub fn pr(&self, member: &Member) -> Option<Pr> {
        if member.lead {
            return None;
        }
        current_run(self.boxes.get(&member.key())?, &member.created)
            .rev()
            .find_map(|e| match &e.body {
                Body::Done { text } => crate::github::first_pr_link(text),
                _ => None,
            })
    }

    /// The context use and limit of its live transcript's last turn, else
    /// those its newest stop recorded, unless a `start` since then began a
    /// fresh session.
    pub fn context_use(&self, name: &str) -> Option<(u64, u64)> {
        if let Some(turn) = self.turns.get(name) {
            return Some(*turn);
        }
        match &self.session_edge(name)?.body {
            Body::Stop(stop) => stop.context.zip(stop.limit),
            _ => None,
        }
    }

    /// Its newest stop or `start`.
    fn session_edge(&self, name: &str) -> Option<&Entry> {
        let mut entries = self.boxes.get(name)?.iter().rev();
        entries.find(|e| matches!(e.body, Body::Stop(_) | Body::Start { .. }))
    }

    /// The non-retired members' reports and stops, newest first, less
    /// stops that left work in flight or unknown, and retracted `gone`s. Equal stamps sort by
    /// member name, then newest-written first within a member.
    pub fn events<'a>(&'a self, view: &'a View) -> Vec<Event<'a>> {
        let names = Names::of(view);
        let mut events: Vec<_> = active(view)
            .flat_map(|m| {
                let (key, shown_as) = (m.key(), names.shown(m));
                let entries = self.boxes.get(&key).map_or(&[][..], Vec::as_slice);
                let shown = |index: usize, entry: &Entry| match &entry.body {
                    Body::Start { .. }
                    | Body::Moved {}
                    | Body::Usage { .. }
                    | Body::SubagentStart(_)
                    | Body::SubagentStop(_) => false,
                    Body::Stop(s) => s.error.is_some() || s.in_flight() == (None, None),
                    Body::Gone { .. } => !retracted(&entries[index + 1..]),
                    _ => true,
                };
                entries
                    .iter()
                    .enumerate()
                    .filter(move |&(index, entry)| shown(index, entry))
                    .map(move |(index, entry)| Event {
                        key: key.clone(),
                        shown: shown_as.clone(),
                        index,
                        entry,
                    })
            })
            .collect();
        events.sort_by(|a, b| (&b.entry.at, &a.key, b.index).cmp(&(&a.entry.at, &b.key, a.index)));
        events
    }

    /// Its latest question has no `start` or `done` after it.
    fn asking(&self, name: &str) -> bool {
        let entries = self.boxes.get(name).map_or(&[][..], Vec::as_slice);
        for entry in entries.iter().rev() {
            match entry.body {
                Body::Question { .. } => return true,
                Body::Done { .. } | Body::Start { .. } => return false,
                _ => {}
            }
        }
        false
    }
}

/// How many of a blocked pane's last lines the detail shows when no reason
/// was recorded.
const TAIL_LINES: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// What the permission hook noted.
    Reason(String),
    /// The pane's last lines, for a block no hook saw.
    Tail(Vec<String>),
}

pub use crate::github::Pr;

fn unreadable(name: &str, path: &Path, e: &anyhow::Error) -> String {
    let (path, fix) = (path.display(), unreadable_fix(path.display(), e));
    format!(
        "warning: {name}: unreadable {path}: {}; fix: {fix}",
        e.root_cause()
    )
}

/// A mailbox entry as the ticker shows it.
pub struct Event<'a> {
    /// Its member's [`Member::key`], and what the ticker calls it.
    pub key: String,
    pub shown: String,
    /// Its place in the member's mailbox, which tells apart entries with equal stamps.
    pub index: usize,
    pub entry: &'a Entry,
}

impl Event<'_> {
    /// Unique across reads even when stamps tie; the stamp tells apart a
    /// recreated mailbox's entries from the old file's at the same index.
    pub fn id(&self) -> (String, usize, String) {
        (self.key.clone(), self.index, self.entry.at.clone())
    }
}

/// What waits on the human: questions, then blocked members, each in
/// display order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Waiting {
    pub questions: usize,
    pub blocked: usize,
    /// `<name> question` or `<name> blocked`, one per thing waiting.
    pub items: Vec<String>,
}

/// What to call each member where its herd isn't shown: `<herd>/<member>`
/// when this machine's own and a followed herd each have one so named.
struct Names<'a>(BTreeMap<&'a str, Vec<(&'a str, bool)>>);

impl<'a> Names<'a> {
    fn of(view: &'a View) -> Names<'a> {
        let mut herds: BTreeMap<&str, Vec<(&str, bool)>> = BTreeMap::new();
        for herd in &view.herds {
            for m in &herd.members {
                let named = herds.entry(&m.name).or_default();
                named.push((&herd.name, m.followed));
            }
        }
        for m in &view.ungrouped {
            herds.entry(&m.name).or_default().push(("", m.followed));
        }
        Names(herds)
    }

    fn shown(&self, member: &Member) -> String {
        let named = self
            .0
            .get(member.name.as_str())
            .map_or(&[][..], Vec::as_slice);
        let herd = named
            .iter()
            .find(|(_, followed)| *followed == member.followed);
        match herd {
            Some((herd, _)) if named.len() > 1 && !herd.is_empty() => {
                format!("{herd}/{}", member.name)
            }
            _ => member.name.clone(),
        }
    }
}

pub fn waiting(view: &View, mail: &Mail) -> Waiting {
    let names = Names::of(view);
    let asking: Vec<_> = active(view)
        .filter(|m| mail.asking(&m.key()))
        .map(|m| format!("{} question", names.shown(m)))
        .collect();
    let blocked: Vec<_> = active(view)
        .filter(|m| m.status == AgentStatus::Blocked)
        .map(|m| format!("{} blocked", names.shown(m)))
        .collect();
    Waiting {
        questions: asking.len(),
        blocked: blocked.len(),
        items: [asking, blocked].concat(),
    }
}

/// Members of the herds, then `ungrouped`, as the view shows them; never
/// the retired.
pub fn active(view: &View) -> impl Iterator<Item = &Member> {
    view.herds
        .iter()
        .flat_map(|h| &h.members)
        .chain(&view.ungrouped)
}
