//! The members' mailboxes as the view reads them: through `report::history`,
//! with no cursor and no lock, so the view never consumes a report that
//! `loopherd reports` or the watch would print.

use std::collections::BTreeMap;
use std::path::Path;

use crate::herd_view::{Member, View};
use crate::herdr::{AgentStatus, Herdr};
use crate::pane_event::{block_reason, retracted};
use crate::report::{Body, Entry, history};

#[derive(Debug, Default)]
pub struct Mail {
    boxes: BTreeMap<String, Vec<Entry>>,
    /// Why each blocked member is blocked, as far as the read could tell.
    blocks: BTreeMap<String, Why>,
    /// A line per mailbox that is missing, unreadable or has bad lines; an
    /// unreadable one names the file and its fix.
    pub warnings: Vec<String>,
}

impl Mail {
    /// The mailboxes of `view`'s members. Retired ones, listed only with
    /// `all`, are read for the detail pane and never warned about.
    pub fn read(dir: &Path, view: &View) -> Mail {
        let mut mail = Mail::default();
        for member in view.retired.iter().flatten() {
            if let Ok((entries, _)) = history(dir, &member.name) {
                mail.boxes.insert(member.name.clone(), entries);
            }
        }
        for member in active(view) {
            let name = &member.name;
            if !crate::report::has_mailbox(dir, name) {
                mail.warnings.push(format!("warning: {name}: no mailbox"));
                continue;
            }
            match history(dir, name) {
                Ok((entries, skipped)) => {
                    if let Some(e) = &skipped.unreadable_flat_file {
                        let flat = crate::report::flat_mailbox_path(dir, name);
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
                        && let Some(reason) = block_reason(dir, name, &entries)
                    {
                        mail.blocks
                            .insert(name.clone(), Why::Reason(reason.to_string()));
                    }
                    mail.boxes.insert(name.clone(), entries);
                }
                Err(e) => {
                    // An unreadable flat file beside mailbox.jsonl lands in
                    // `skipped`, so here it failed only if it stands alone.
                    let path = crate::report::mailbox_path(dir, name);
                    let path = if path.exists() {
                        path
                    } else {
                        crate::report::flat_mailbox_path(dir, name)
                    };
                    mail.warnings.push(unreadable(name, &path, &e));
                }
            }
        }
        mail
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

    /// The PR its newest `done` report links to last (`…/pull/<n>`), if any:
    /// an earlier link is more often a PR it built on than one it opened.
    pub fn pr(&self, name: &str) -> Option<Pr> {
        let entries = self.boxes.get(name)?;
        let text = entries.iter().rev().find_map(|e| match &e.body {
            Body::Done { text } => Some(text),
            _ => None,
        })?;
        text.split_whitespace().rev().find_map(pr_link)
    }

    /// The context use and limit its newest stop recorded, unless a
    /// `start` since then began a fresh session.
    pub fn context_use(&self, name: &str) -> Option<(u64, u64)> {
        let entries = self.boxes.get(name)?;
        let newest = entries
            .iter()
            .rev()
            .find(|e| matches!(e.body, Body::Stop(_) | Body::Start { .. }))?;
        match &newest.body {
            Body::Stop(stop) => stop.context.zip(stop.limit),
            _ => None,
        }
    }

    /// The non-retired members' reports and stops, newest first, less
    /// stops that left work in flight or unknown, and retracted `gone`s. Equal stamps sort by
    /// member name, then newest-written first within a member.
    pub fn events<'a>(&'a self, view: &'a View) -> Vec<Event<'a>> {
        let mut events: Vec<_> = active(view)
            .flat_map(|m| {
                let entries = self.boxes.get(&m.name).map_or(&[][..], Vec::as_slice);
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
                    .map(|(index, entry)| Event {
                        name: m.name.as_str(),
                        index,
                        entry,
                    })
            })
            .collect();
        events.sort_by(|a, b| (&b.entry.at, a.name, b.index).cmp(&(&a.entry.at, b.name, a.index)));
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
    /// What the permission hook recorded.
    Reason(String),
    /// The pane's last lines, for a block no hook saw.
    Tail(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub number: u64,
    pub url: String,
}

/// `word`'s `http(s)://…/pull/<n>` link, less anything after the number.
fn pr_link(word: &str) -> Option<Pr> {
    let start = word.find("https://").or_else(|| word.find("http://"))?;
    let link = &word[start..];
    let (before, after) = link.split_once("/pull/")?;
    let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let number = after[..digits].parse().ok()?;
    let url = format!("{before}/pull/{number}");
    Some(Pr { number, url })
}

fn unreadable(name: &str, path: &Path, e: &anyhow::Error) -> String {
    let path = path.display();
    format!(
        "warning: {name}: unreadable {path}: {}; fix: make {path} readable",
        e.root_cause()
    )
}

/// A mailbox entry as the ticker shows it.
pub struct Event<'a> {
    pub name: &'a str,
    /// Its place in the member's mailbox, which tells apart entries with equal stamps.
    pub index: usize,
    pub entry: &'a Entry,
}

impl Event<'_> {
    /// Unique across reads even when stamps tie; the stamp tells apart a
    /// recreated mailbox's entries from the old file's at the same index.
    pub fn id(&self) -> (String, usize, String) {
        (self.name.to_string(), self.index, self.entry.at.clone())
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

pub fn waiting(view: &View, mail: &Mail) -> Waiting {
    let asking: Vec<_> = active(view)
        .filter(|m| mail.asking(&m.name))
        .map(|m| format!("{} question", m.name))
        .collect();
    let blocked: Vec<_> = active(view)
        .filter(|m| m.status == AgentStatus::Blocked)
        .map(|m| format!("{} blocked", m.name))
        .collect();
    Waiting {
        questions: asking.len(),
        blocked: blocked.len(),
        items: [asking, blocked].concat(),
    }
}

/// Members of the herds, then `ungrouped`, as the view shows them; never
/// the retired.
fn active(view: &View) -> impl Iterator<Item = &Member> {
    view.herds
        .iter()
        .flat_map(|h| &h.members)
        .chain(&view.ungrouped)
}
