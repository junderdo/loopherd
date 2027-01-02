//! A joined machine's copy of its herds' mailboxes: each member's file grows
//! by what the herd's log and fold hold past it, and keeps what the fold has
//! cut since. A `missing` entry stands for those cut before they were copied.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Place, Synced, lock_briefly, write_replacing};
use crate::herd_log::Event;
use crate::herd_state::mailboxes;
use crate::report::{Body, Entry};

/// The end of a mailbox: its entries from index `start` on.
struct Tail<'a> {
    start: usize,
    /// The question open at `start`, with its index before it.
    question: Option<(usize, &'a Value)>,
    entries: Vec<&'a Value>,
}

impl Place {
    /// Brings the copy of a herd's mailboxes in step with `synced`, its fold,
    /// and `events`, those folded last, which may hold entries it cut.
    pub(super) fn copy_mailboxes(&self, events: &[Event], synced: &Synced) -> Result<()> {
        let folded = synced.state["mailboxes"].as_object();
        let folded = folded.filter(|mailboxes| !mailboxes.is_empty());
        let appended = appended(events);
        if folded.is_none() && appended.is_empty() {
            return Ok(());
        }
        let _held = lock_briefly(&self.mailboxes.join(".copy.lock"))?;
        for (member, tail) in &appended {
            copy(&self.mailboxes, member, tail, None)?;
        }
        for (member, entries) in folded.into_iter().flatten() {
            let tail = Tail {
                start: mailboxes::start(&synced.state, member),
                question: mailboxes::cut_question(&synced.state, member),
                entries: entries.as_array().into_iter().flatten().collect(),
            };
            copy(&self.mailboxes, member, &tail, Some(synced.cursor))?;
        }
        Ok(())
    }
}

/// What `events` leave at the end of each mailbox they append to.
fn appended(events: &[Event]) -> BTreeMap<&str, Tail<'_>> {
    let mut tails: BTreeMap<&str, Tail> = BTreeMap::new();
    for Event { body, .. } in events {
        let Some(member) = body["member"].as_str() else {
            continue;
        };
        match (body["kind"].as_str(), body["index"].as_u64()) {
            (Some("ledger.member_removed"), _) => drop(tails.remove(member)),
            (Some("mailbox.appended"), Some(index)) => {
                let index = index as usize;
                let tail = tails.entry(member).or_insert(Tail {
                    start: index,
                    question: None,
                    entries: vec![],
                });
                if index < tail.start || index > tail.start + tail.entries.len() {
                    tail.start = index;
                }
                tail.entries.truncate(index - tail.start);
                tail.entries.push(&body["entry"]);
            }
            _ => {}
        }
    }
    tails
}

/// Brings `member`'s file in `dir` in step with `tail`, only appending when
/// the file is the start of it, so the cursors into it stay good. Entries
/// between the two are noted as missing, found by the sync through `seq`;
/// without one, a tail that starts past the file is left out.
fn copy(dir: &Path, member: &str, tail: &Tail, seq: Option<u64>) -> Result<()> {
    let path = crate::report::local::mailbox(dir, member);
    let held = fs::read_to_string(&path).unwrap_or_default();
    // The lines before `tail`, by bytes and by the entries they stand for.
    let (mut before, mut index) = (0, 0);
    for line in held.split_inclusive('\n') {
        let next = entries_in(line).saturating_add(index);
        if index == tail.start || next > tail.start {
            break;
        }
        (before, index) = (before + line.len(), next);
    }
    let mut text = String::new();
    if index < tail.start {
        let Some(seq) = seq else {
            return Ok(());
        };
        text = missing(index, tail, seq)?;
    }
    text.extend(tail.entries.iter().map(|entry| format!("{entry}\n")));
    let (before, after) = held.split_at(before);
    // A sync that read less than another did leaves that one's copy alone.
    if after.starts_with(&text) {
        return Ok(());
    }
    match text.strip_prefix(after) {
        Some(more) => {
            fs::create_dir_all(path.parent().expect("a mailbox is in a folder"))?;
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(more.as_bytes()))
                .with_context(|| format!("write {}", path.display()))
        }
        None => {
            let lines = after.split_inclusive('\n').zip(text.split_inclusive('\n'));
            let alike = lines.take_while(|(held, now)| held == now);
            let same = before.len() + alike.map(|(held, _)| held.len()).sum::<usize>();
            crate::report::replace_mailbox(dir, member, same, || {
                write_replacing(&path, &format!("{before}{text}"))
            })
        }
    }
}

/// How many of the mailbox's entries `line` of a copy stands for.
fn entries_in(line: &str) -> usize {
    // Most lines are parsed only when they are printed.
    if !line.contains(r#""kind":"missing""#) {
        return 1;
    }
    match serde_json::from_str::<Entry>(line).map(|entry| entry.body) {
        Ok(Body::Missing { count, .. }) => count,
        _ => 1,
    }
}

/// The lines standing for the entries from `index` to `tail`'s start, the
/// question still open there among them.
fn missing(index: usize, tail: &Tail, seq: u64) -> Result<String> {
    let note = |count: usize, next: Option<&&Value>| -> Result<String> {
        if count == 0 {
            return Ok(String::new());
        }
        let body = Body::Missing { count, seq };
        let mut entry = Entry::new(SystemTime::now(), body);
        // Dated as the entry after it, which it is printed before.
        if let Some(at) = next.and_then(|next| next["at"].as_str()) {
            entry.at = at.to_string();
        }
        Ok(serde_json::to_string(&entry)? + "\n")
    };
    let kept = tail.entries.first();
    match tail.question.filter(|(asked, _)| *asked >= index) {
        Some((asked, question)) => Ok(format!(
            "{}{question}\n{}",
            note(asked - index, Some(&question))?,
            note(tail.start - asked - 1, kept)?
        )),
        None => note(tail.start - index, kept),
    }
}
