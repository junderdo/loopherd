//! A joined machine's outbox: its own members' writes, queued as host verbs
//! for `loopherd host` to send to the authority in order (D328).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::requests::{LastPublishers, RATE_LIMITED_MIN_WAIT};
use crate::authority::Authority;
use crate::herd_log::{Appended, Event, HerdLog, LogError};
use crate::herd_state;
use crate::herdr::Agent;
use crate::joined::{Place, Synced, write_replacing, write_replacing_flushed};
use crate::lock::{self, Lock};

/// `$STATE/authority/outbox/`: per herd, `<herd>.jsonl` holds the queued
/// writes and `<herd>.queued` the state they bring the authority to.
pub struct Outbox {
    dir: PathBuf,
    /// Which herds this machine follows, the only ones queued or sent (D508); a test's is every one.
    place: Option<Place>,
}

/// What one [`Outbox::queue`] did.
#[derive(Debug, Default)]
pub struct QueuePass {
    /// The herds whose writes here are all queued.
    pub in_step: BTreeSet<String>,
    /// Why each other herd's aren't, naming it.
    pub failed: Vec<anyhow::Error>,
}

/// A herd's queued writes that aren't settled on the authority.
#[derive(Debug, Default)]
pub struct Unsettled {
    /// How many it doesn't have.
    pub unsent: usize,
    /// How many it has that the herd's publisher hasn't taken or refused yet.
    pub unanswered: usize,
    /// Why the next one waits, while the authority refuses it for now.
    pub held: Option<String>,
}

impl Outbox {
    #[cfg(test)]
    pub fn in_state(state: &Path) -> Self {
        Outbox {
            dir: state.join("authority").join("outbox"),
            place: None,
        }
    }

    /// The outbox in `state` of the herds `place` follows.
    pub fn following(place: Place, state: &Path) -> Self {
        Outbox {
            dir: state.join("authority").join("outbox"),
            place: Some(place),
        }
    }

    fn follows(&self, herd: &str) -> bool {
        self.place.as_ref().is_none_or(|place| place.follows(herd))
    }

    /// Queues the host verbs that bring each herd's members hosted here, as
    /// last queued, in step with `authority`'s stores. Pane states come from
    /// `agents`, herdr's answer; with `None` they stay as last queued. A herd
    /// that fails doesn't hold up the others.
    pub fn queue(
        &self,
        authority: &dyn Authority,
        home: &Path,
        agents: Option<&[Agent]>,
    ) -> Result<QueuePass> {
        let ledger = authority.ledger();
        let label = ledger.host().context("this machine has no host label")?;
        let members = || -> Result<BTreeSet<String>> {
            let entries = ledger.entries()?.into_values();
            let own = entries.filter(|r| r.host.as_deref() == Some(label));
            let herds = own.filter_map(|r| r.herd);
            Ok(herds.filter(|herd| self.follows(herd)).collect())
        };
        // A machine that runs no member of a followed herd makes no outbox.
        if members()?.is_empty() && !self.dir.exists() {
            return Ok(QueuePass::default());
        }
        let _held = self.lock()?;
        let mut herds = members()?;
        // A herd whose members here all left the ledger still owes their removal.
        herds.extend(self.herds_with(".queued")?);
        let observer = herd_state::Observer::new(authority, home)?;
        let mut mailboxes = herd_state::MailboxCache::default();
        let mut ids = WriteIds::load(&self.dir.join("ids.json"), label)?;
        let mut queue_herd = |herd: &str| -> Result<()> {
            let queued = self.last_queued(herd);
            let observed = observer
                .observe(herd, &mut mailboxes)
                .with_context(|| format!("read {herd}'s stores"))?;
            let mut own = own_members(&observed, label);
            super::mirror::add_panes(&mut own, &queued, agents, Some(label));
            let verbs: Vec<Value> = herd_state::diff(&queued, &own)
                .into_iter()
                .filter_map(host_verb)
                .collect();
            if !verbs.is_empty() {
                let reserved = ids.reserve(verbs.len() as u64);
                let first = reserved.with_context(|| format!("queue {herd}'s writes"))?;
                let lines: String = (first..)
                    .zip(verbs)
                    .map(|(n, body)| format!("{}\n", json!({"write_id": ids.id(n), "body": body})))
                    .collect();
                self.append(herd, &lines)?;
            }
            if own != queued {
                write_replacing(&self.queued_file(herd), &serde_json::to_string(&own)?)?;
            }
            Ok(())
        };
        let mut pass = QueuePass::default();
        for herd in herds {
            match queue_herd(&herd) {
                Ok(()) => drop(pass.in_step.insert(herd)),
                Err(e) => pass.failed.push(e),
            }
        }
        Ok(pass)
    }

    /// Takes what `folds`, the authority's herds, hold of `label`'s members
    /// as what was last queued, so the next [`Outbox::queue`] queues what the
    /// authority lacks. A write in flight counts as held, and so does one the
    /// authority refused, until `<herd>.refused` no longer lists it. Those
    /// refused because the herd had no log are taken off it, as it has one now
    /// (D557).
    pub fn rebase<'a>(
        &self,
        folds: impl IntoIterator<Item = (&'a String, &'a Synced)>,
        label: &str,
    ) -> Result<()> {
        let _held = self.lock()?;
        let queued = self.herds_with(".queued").unwrap_or_default();
        for (herd, synced) in folds {
            let mut fold = synced.state.clone();
            for body in self.in_flight(herd)? {
                let event = Event {
                    seq: 0,
                    write_id: String::new(),
                    body,
                };
                herd_state::fold(&mut fold, &event);
            }
            self.fold_refused(herd, &mut fold);
            let mut known = own_members(&fold, label);
            super::mirror::add_panes(&mut known, &fold, None, Some(label));
            if queued.contains(herd) || known != herd_state::empty() {
                write_replacing(&self.queued_file(herd), &serde_json::to_string(&known)?)?;
            }
            // Last, so a rebase that failed is tried again.
            self.forget_refused_without_log(herd)?;
        }
        Ok(())
    }

    /// Whether `<herd>.refused` lists a write refused because the herd had no log.
    pub fn refused_without_log(&self, herd: &str) -> bool {
        let refused = self.refused_in(herd);
        refused.iter().any(|refused| refused.code == NO_LOG)
    }

    fn forget_refused_without_log(&self, herd: &str) -> Result<()> {
        if !self.refused_without_log(herd) {
            return Ok(());
        }
        let path = self.refused_file(herd);
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let without_log = |line: &str| {
            serde_json::from_str::<Refused>(line).is_ok_and(|refused| refused.code == NO_LOG)
        };
        let left: String = (text.split_inclusive('\n'))
            .filter(|line| !without_log(line))
            .collect();
        match left.is_empty() {
            true => fs::remove_file(&path).with_context(|| format!("remove {}", path.display())),
            false => write_replacing(&path, &left),
        }
    }

    /// Folds onto `fold` each write that would bring it to what was last
    /// queued and that the authority has refused: sent again, it would be
    /// refused again. One refused for its reused ID is left out, since a new
    /// ID cures it, and so is one refused because the herd had no log.
    fn fold_refused(&self, herd: &str, fold: &mut Value) {
        let refused: Vec<Value> = self
            .refused_in(herd)
            .into_iter()
            .filter(|refused| ![REUSED, NO_LOG].contains(&refused.code.as_str()))
            .map(|refused| refused.body)
            .collect();
        for body in herd_state::diff(fold, &self.last_queued(herd)) {
            if host_verb(body.clone()).is_some_and(|verb| refused.contains(&verb)) {
                let event = Event {
                    seq: 0,
                    write_id: String::new(),
                    body,
                };
                herd_state::fold(fold, &event);
            }
        }
    }

    fn queued_file(&self, herd: &str) -> PathBuf {
        self.dir.join(format!("{herd}.queued"))
    }

    /// The state `herd`'s writes queued so far bring the authority to, `null` when that's lost.
    fn last_queued(&self, herd: &str) -> Value {
        fs::read_to_string(self.queued_file(herd))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)
    }

    /// The events of `herd`'s queued writes that may not be on the authority yet.
    fn in_flight(&self, herd: &str) -> Result<Vec<Value>> {
        let path = self.dir.join(format!("{herd}.jsonl"));
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            read => read.with_context(|| format!("read {}", path.display()))?,
        };
        let lines = complete_lines(&text);
        let sent = Sent::load(&self.dir.join(format!("{herd}.sent")))?;
        let first = match sent.sent_from(&lines) {
            true => sent.first_in_flight(),
            false => 0,
        };
        let queued = lines[first.min(lines.len())..]
            .iter()
            .filter_map(|line| serde_json::from_str::<Queued>(line).ok());
        Ok(queued.filter_map(|q| host_event(q.body)).collect())
    }

    fn lock(&self) -> Result<Lock> {
        fs::create_dir_all(&self.dir).with_context(|| format!("create {}", self.dir.display()))?;
        let lock = self.dir.join(".lock");
        let file = lock::open(&lock).with_context(|| format!("open {}", lock.display()))?;
        Lock::wait(file, lock::BRIEF).with_context(|| format!("lock {}", lock.display()))
    }

    /// Sends each herd's queued writes after its `<herd>.sent` cursor, one at
    /// a time and in order, advancing the cursor on each ack; a duplicate
    /// counts as sent. A write that fails stops its herd until the next call.
    /// Returns what failed and each write dropped, one line each.
    pub fn send(&self, log: &dyn HerdLog, now: SystemTime) -> Vec<String> {
        match self.herds_with(".jsonl") {
            Err(_) if !self.dir.exists() => vec![],
            Err(e) => vec![format!("{e:#}")],
            Ok(herds) => herds
                .iter()
                .flat_map(|herd| self.send_herd(log, herd, now))
                .collect(),
        }
    }

    fn send_herd(&self, log: &dyn HerdLog, herd: &str, now: SystemTime) -> Vec<String> {
        let failed = |e: anyhow::Error| vec![format!("send {herd}'s queued writes: {e:#}")];
        let path = self.dir.join(format!("{herd}.jsonl"));
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => return failed(anyhow!(e).context(format!("read {}", path.display()))),
        };
        let lines = complete_lines(&text);
        let cursor = self.dir.join(format!("{herd}.sent"));
        let mut sent = match Sent::load(&cursor) {
            Ok(sent) => sent,
            Err(e) => return failed(e),
        };
        if !sent.sent_from(&lines) {
            sent = Sent {
                awaiting: std::mem::take(&mut sent.awaiting),
                answers_read: sent.answers_read,
                ..Sent::default()
            };
        }
        let mut said = match self.send_lines(log, herd, &lines, &mut sent, now) {
            Ok(dropped) => dropped,
            Err(e) => failed(e),
        };
        match self.read_answers(log, herd, &lines, &mut sent, now) {
            Ok(refusals) => said.extend(refusals),
            // The answers are read again next pass.
            Err(e) => said.push(format!("{e:#}")),
        }
        if let Err(e) = self.trim(herd, &lines, &mut sent) {
            said.extend(failed(e));
        }
        if let Err(e) = sent.save(&cursor) {
            said.extend(failed(e));
        }
        said
    }

    /// Drops the start of `herd`'s outbox, read as `lines`, that the
    /// authority has acked and answered. A crash before `sent` is saved leaves
    /// a cursor that doesn't match the outbox, which sends what's left of it again.
    fn trim(&self, herd: &str, lines: &[&str], sent: &mut Sent) -> Result<()> {
        let done = sent.first_in_flight();
        if done == 0 {
            return Ok(());
        }
        let _held = self.lock()?;
        let path = self.dir.join(format!("{herd}.jsonl"));
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        if let Some(left) = text.strip_prefix(&lines[..done].concat()) {
            write_replacing_flushed(&path, left)?;
            sent.trimmed(done);
        }
        Ok(())
    }

    /// Sends `lines` after `sent`'s cursor, saving it after each; returns the
    /// writes refused for good, which are dropped.
    fn send_lines(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        lines: &[&str],
        sent: &mut Sent,
        now: SystemTime,
    ) -> Result<Vec<String>> {
        if let Some(held) = sent.held.as_ref().filter(|held| held.waits_at(now)) {
            bail!("{}", held.why);
        }
        let cursor = self.dir.join(format!("{herd}.sent"));
        let mut dropped = vec![];
        for (line, text) in lines.iter().enumerate().skip(sent.lines) {
            let Queued { write_id, body } = serde_json::from_str(text)
                .with_context(|| format!("parse line {} of {herd}'s outbox", line + 1))?;
            let verb = body["verb"].as_str().unwrap_or_default().to_string();
            match log.append(herd, &write_id, body.clone()) {
                Ok(Appended::New(seq) | Appended::Duplicate(seq)) => {
                    sent.held = None;
                    let awaited = Awaited {
                        write_id: write_id.clone(),
                        verb,
                        line,
                    };
                    sent.await_answer(seq, awaited);
                }
                Err(
                    e @ (LogError::Transport(_)
                    | LogError::Undecodable(_)
                    | LogError::Internal(_)
                    | LogError::HostNotConnected(_)
                    | LogError::HostOutOfDate(_)),
                ) => {
                    // What held it before is no longer why it isn't sent.
                    sent.held = None;
                    return Err(anyhow!(e).context(format!("write {write_id}")));
                }
                Err(refusal) => match Held::by(&write_id, &refusal, now) {
                    Some(held) => {
                        let why = held.why.clone();
                        sent.held = Some(held);
                        sent.save(&cursor)?;
                        bail!("{why}");
                    }
                    None => {
                        sent.held = None;
                        let (code, message) = (refusal.code(), refusal.to_string());
                        let refused =
                            Refused::new(herd, &write_id, &verb, body, code, &message, now);
                        if self.keep_refused(herd, &refused)? {
                            dropped.push(refused.line());
                        }
                    }
                },
            }
            sent.lines = line + 1;
            sent.last = Some(write_id);
            sent.save(&cursor)?;
        }
        Ok(dropped)
    }

    /// Drops from `sent.awaiting` the writes the herd's host has answered, and
    /// lists those it refused with code 2, returning one line for each. One
    /// that can't be listed is still awaited, so its answer is read again.
    fn read_answers(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        lines: &[&str],
        sent: &mut Sent,
        now: SystemTime,
    ) -> Result<Vec<String>> {
        if sent.awaiting.is_empty() {
            return Ok(vec![]);
        }
        let mut dropped_through = 0;
        let events = match log.read_after(herd, sent.answers_read) {
            Err(LogError::CursorCompacted { compacted, .. }) => {
                dropped_through = compacted;
                log.read_after(herd, compacted)
            }
            // Another history's, or none: the writes awaited went with theirs.
            Err(LogError::CursorAhead { .. } | LogError::UnknownHerd(_)) => {
                sent.awaiting.clear();
                sent.answers_read = 0;
                return Ok(vec![]);
            }
            read => read,
        }
        .with_context(|| format!("read {herd}'s answers"))?;
        let awaited = |e: &&Event| {
            let request = e.body["request"].as_u64();
            e.body["kind"] == "request.done"
                && request.is_some_and(|r| sent.awaiting.contains_key(&r))
        };
        let answers: Vec<&Event> = events.iter().filter(awaited).collect();
        let mut said = vec![];
        let mut unlisted = BTreeMap::new();
        let mut read_through = events.last().map_or(dropped_through, |last| last.seq);
        if !answers.is_empty() {
            let published = (LastPublishers::default().history(log, herd))
                .with_context(|| format!("read {herd}'s host"))?;
            for answer in answers {
                let Some(request) = answer.body["request"].as_u64() else {
                    continue;
                };
                if !published.counts(answer, request, None) {
                    // Read again next time, as its writer may publish the herd yet.
                    read_through = read_through.min(answer.seq - 1);
                    continue;
                }
                let Some(awaited) = sent.awaiting.remove(&request) else {
                    continue;
                };
                if answer.body["code"] != 2 {
                    continue;
                }
                let message = answer.body["message"].as_str().unwrap_or_default();
                let Awaited { write_id, verb, .. } = &awaited;
                let body = awaited.body(lines);
                let refused = Refused::new(herd, write_id, verb, body, "code 2", message, now);
                match self.keep_refused(herd, &refused) {
                    Ok(true) => said.push(refused.line()),
                    Ok(false) => {}
                    Err(e) => {
                        said.push(format!("list {herd}'s refused write {write_id:?}: {e:#}"));
                        read_through = read_through.min(answer.seq - 1);
                        unlisted.insert(request, awaited);
                    }
                }
            }
        }
        sent.awaiting
            .retain(|&request, _| request > dropped_through);
        sent.awaiting.append(&mut unlisted);
        sent.answers_read = sent.answers_read.max(read_through);
        Ok(said)
    }

    /// What of `herd`'s queued writes its publisher hasn't answered.
    pub fn unsettled(&self, herd: &str) -> Result<Unsettled> {
        let path = self.dir.join(format!("{herd}.jsonl"));
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Unsettled::default()),
            read => read.with_context(|| format!("read {}", path.display()))?,
        };
        let lines = complete_lines(&text);
        let sent = Sent::load(&self.dir.join(format!("{herd}.sent")))?;
        // A cursor that doesn't match has the outbox sent again from its start.
        let first_unsent = match sent.sent_from(&lines) {
            true => sent.lines,
            false => 0,
        };
        Ok(Unsettled {
            unsent: lines.len().saturating_sub(first_unsent),
            unanswered: sent.awaiting.len(),
            held: sent.held.map(|held| held.why),
        })
    }

    /// Each herd's next write while the authority refuses it for now, one line each.
    pub fn held(&self) -> Vec<String> {
        let herds = self.herds_with(".sent").unwrap_or_default();
        let held = |herd: &String| {
            let sent = Sent::load(&self.dir.join(format!("{herd}.sent"))).ok()?;
            Some(format!("herd {herd}'s outbox: {}", sent.held?.why))
        };
        herds.iter().filter_map(held).collect()
    }

    /// The writes the authority refused for good, which were dropped, one line each.
    pub fn refused(&self) -> Vec<String> {
        let herds = self.herds_with(".refused").unwrap_or_default();
        let refused = herds.iter().flat_map(|herd| self.refused_in(herd));
        refused.map(|refused| refused.line()).collect()
    }

    fn refused_file(&self, herd: &str) -> PathBuf {
        self.dir.join(format!("{herd}.refused"))
    }

    fn refused_in(&self, herd: &str) -> Vec<Refused> {
        let text = fs::read_to_string(self.refused_file(herd)).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Appends `refused` to `<herd>.refused` unless that write is there
    /// already; returns whether it was new.
    fn keep_refused(&self, herd: &str, refused: &Refused) -> Result<bool> {
        let path = self.refused_file(herd);
        let mut kept = self.refused_in(herd).into_iter();
        if kept.any(|kept| kept.write_id == refused.write_id) {
            return Ok(false);
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        writeln!(file, "{}", serde_json::to_string(refused)?)
            .with_context(|| format!("write {}", path.display()))?;
        Ok(true)
    }

    fn herds_with(&self, suffix: &str) -> Result<Vec<String>> {
        let listed =
            fs::read_dir(&self.dir).with_context(|| format!("read {}", self.dir.display()))?;
        let mut herds = vec![];
        for entry in listed {
            let name = entry?.file_name().to_string_lossy().to_string();
            // A followed herd's writes wait here even before it is first synced.
            if let Some(herd) = name.strip_suffix(suffix)
                && self.place.as_ref().is_none_or(|place| place.takes(herd))
            {
                herds.push(herd.to_string());
            }
        }
        Ok(herds)
    }

    /// Appends `lines` after the last whole line: a crash mid-append left
    /// any part line before `<herd>.queued` moved, so it is queued again.
    fn append(&self, herd: &str, lines: &str) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let path = self.dir.join(format!("{herd}.jsonl"));
        // Not append mode: Windows refuses to truncate through an append-only handle.
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        // The whole file is read only after a crash left a part line.
        let whole_lines = |file: &mut fs::File| -> std::io::Result<u64> {
            let len = file.seek(SeekFrom::End(0))?;
            let mut last = [0u8];
            if len == 0 {
                return Ok(0);
            }
            file.seek(SeekFrom::Start(len - 1))?;
            file.read_exact(&mut last)?;
            if last == *b"\n" {
                return Ok(len);
            }
            let mut held = vec![];
            file.seek(SeekFrom::Start(0))?;
            file.read_to_end(&mut held)?;
            let end = held.iter().rposition(|&b| b == b'\n');
            Ok(end.map_or(0, |at| at + 1) as u64)
        };
        whole_lines(&mut file)
            .and_then(|whole| {
                file.set_len(whole)?;
                file.seek(SeekFrom::Start(whole))?;
                file.write_all(lines.as_bytes())?;
                file.sync_all()
            })
            .with_context(|| format!("write {}", path.display()))
    }
}

/// `observed`'s stores of the members whose record names `label` as their host.
fn own_members(observed: &Value, label: &str) -> Value {
    let mut own = herd_state::empty();
    let members = observed["ledger"].as_object().into_iter().flatten();
    for (name, _) in members.filter(|(_, record)| record["host"] == label) {
        let others = ["ledger", "marks", "handoffs"];
        for store in others.into_iter().chain(herd_state::mailboxes::STORES) {
            if !observed[store][name].is_null() {
                own[store][name] = observed[store][name].clone();
            }
        }
    }
    own
}

/// A queued write the authority refused for good, kept in `<herd>.refused`.
#[derive(Serialize, Deserialize)]
struct Refused {
    herd: String,
    at: String,
    write_id: String,
    verb: String,
    /// The request itself, `null` when its line had left the outbox.
    #[serde(default)]
    body: Value,
    code: String,
    message: String,
}

/// The `code` of a write refused because its ID was already used for another.
const REUSED: &str = "write_id_reused";

/// The `code` of a write refused because its herd had no log, as once deleted.
const NO_LOG: &str = "unknown_herd";

impl Refused {
    fn new(
        herd: &str,
        write_id: &str,
        verb: &str,
        body: Value,
        code: &str,
        message: &str,
        at: SystemTime,
    ) -> Refused {
        Refused {
            herd: herd.into(),
            at: humantime::format_rfc3339_seconds(at).to_string(),
            write_id: write_id.into(),
            verb: verb.into(),
            body,
            code: code.into(),
            message: message.into(),
        }
    }

    fn line(&self) -> String {
        let Refused {
            herd,
            at,
            write_id,
            verb,
            code,
            message,
            ..
        } = self;
        format!(
            "herd {herd}, {at}: the authority refused queued write {write_id:?} ({verb}) with {code}, so it was dropped: {message}"
        )
    }
}

/// `<herd>.sent`: how far `loopherd host` has sent the herd's outbox.
#[derive(Default, Serialize, Deserialize)]
struct Sent {
    /// The outbox's lines the authority has acked or refused for good, from
    /// its start, less those trimmed.
    lines: usize,
    /// The write ID of the last of them, so an outbox lost under the cursor is sent from its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<String>,
    /// Why the next line waits, while the authority refuses it for now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held: Option<Held>,
    /// Writes sent whose `request.done` hasn't come, by the request's `seq`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    awaiting: BTreeMap<u64, Awaited>,
    /// The last event read for their answers.
    #[serde(default)]
    answers_read: u64,
}

#[derive(Serialize, Deserialize)]
struct Awaited {
    write_id: String,
    verb: String,
    /// Its line in the outbox, from 0.
    line: usize,
}

impl Awaited {
    /// The request as queued in `lines`, `null` when its line has left them.
    fn body(&self, lines: &[&str]) -> Value {
        let queued = lines
            .get(self.line)
            .and_then(|line| serde_json::from_str::<Queued>(line).ok())
            .filter(|queued| queued.write_id == self.write_id);
        queued.map_or(Value::Null, |queued| queued.body)
    }
}

#[derive(Deserialize)]
struct Queued {
    write_id: String,
    body: Value,
}

/// `text`'s lines with their newline: a line still being written has none yet.
fn complete_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
        .collect()
}

#[derive(Serialize, Deserialize)]
struct Held {
    why: String,
    /// Not sent again before this, in ms since the Unix epoch; `None` sends it again on every pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until_ms: Option<u64>,
}

impl Held {
    /// `write_id`, held at `now` by `refusal` when it refuses for now:
    /// `rate_limited` or `quota_exceeded`, or by turning this machine away.
    /// `None` for a refusal for good.
    fn by(write_id: &str, refusal: &LogError, now: SystemTime) -> Option<Held> {
        match refusal {
            LogError::RateLimited { retry_after_ms, .. } => {
                let wait = Duration::from_millis(*retry_after_ms).max(RATE_LIMITED_MIN_WAIT);
                Some(Held {
                    why: format!(
                        "the authority refused write {write_id:?} with rate_limited; \
                         it's sent again after {} ms",
                        wait.as_millis()
                    ),
                    until_ms: Some(unix_ms(now + wait)),
                })
            }
            LogError::QuotaExceeded { message, .. } => Some(Held {
                why: format!(
                    "the authority refused write {write_id:?} with quota_exceeded: {message}; \
                     it's sent again each pass, and the writes queued after it wait"
                ),
                until_ms: None,
            }),
            // The log keeps the wait and answers without connecting until it's
            // over. The answer may be an old one, so a wait counted from now would run past it.
            LogError::ServicePaused { .. } | LogError::AccountSuspended { .. } => Some(Held {
                why: format!(
                    "{refusal}; write {write_id:?} and those queued after it are kept, \
                     and sent once it takes them"
                ),
                until_ms: None,
            }),
            _ => None,
        }
    }

    fn waits_at(&self, now: SystemTime) -> bool {
        self.until_ms.is_some_and(|until| unix_ms(now) < until)
    }
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Sent {
    /// A cursor that doesn't parse sends the outbox again, which applies nothing twice.
    fn load(path: &Path) -> Result<Sent> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Sent::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    /// Whether the cursor counts into `lines`: its last write is where it says.
    fn sent_from(&self, lines: &[&str]) -> bool {
        let Some(last) = self.lines.checked_sub(1) else {
            return true;
        };
        let queued = lines
            .get(last)
            .and_then(|l| serde_json::from_str::<Queued>(l).ok());
        queued.is_some_and(|q| self.last.as_ref().is_none_or(|id| *id == q.write_id))
    }

    fn await_answer(&mut self, seq: u64, awaited: Awaited) {
        // A duplicate's answer may be behind what was read.
        self.answers_read = self.answers_read.min(seq - 1);
        self.awaiting.insert(seq, awaited);
    }

    /// The first line that may not be on the authority yet: unsent, or sent and unanswered.
    fn first_in_flight(&self) -> usize {
        let awaited = self.awaiting.values().map(|a| a.line);
        awaited.chain([self.lines]).min().unwrap_or(self.lines)
    }

    /// Counts from the outbox's new start, its first `count` lines gone.
    fn trimmed(&mut self, count: usize) {
        self.lines -= count;
        if self.lines == 0 {
            self.last = None;
        }
        for awaited in self.awaiting.values_mut() {
            awaited.line -= count;
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_replacing(path, &serde_json::to_string(self)?)
    }
}

/// Each event family a member's host writes, and the host verb that writes it.
const HOST_VERBS: [(&str, &str); 8] = [
    ("ledger.member_set", "member_set"),
    ("ledger.member_removed", "member_removed"),
    ("mailbox.appended", "mailbox_append"),
    ("marks.set", "mark_set"),
    ("marks.removed", "mark_removed"),
    ("handoff.written", "handoff_written"),
    ("handoff.set_aside", "handoff_set_aside"),
    ("pane.state", "pane_state"),
];

/// The request writing the change `event` folds in, for an event a member's
/// host writes; `None` for the rest, which the herd's host writes.
fn host_verb(mut event: Value) -> Option<Value> {
    let kind = event["kind"].as_str()?;
    let (_, verb) = HOST_VERBS.iter().find(|(k, _)| *k == kind)?;
    event["kind"] = json!("request");
    event["verb"] = json!(verb);
    Some(event)
}

/// The event a host verb's `request` folds in once applied.
fn host_event(mut request: Value) -> Option<Value> {
    let verb = request["verb"].as_str()?;
    let (kind, _) = HOST_VERBS.iter().find(|(_, v)| *v == verb)?;
    request["kind"] = json!(kind);
    request.as_object_mut()?.remove("verb");
    Some(request)
}

/// This install's write IDs, `<device>-<random part>-<counter>`, the random
/// part and the last counter used kept in `ids.json`.
struct WriteIds {
    path: PathBuf,
    device: String,
    kept: Kept,
}

#[derive(Serialize, Deserialize)]
struct Kept {
    random: String,
    last: u64,
}

impl WriteIds {
    fn load(path: &Path, device: &str) -> Result<WriteIds> {
        let kept = match fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut bytes = [0u8; 4];
                getrandom::fill(&mut bytes).expect("the system's random source");
                Kept {
                    random: crate::serve::hex(&bytes),
                    last: 0,
                }
            }
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(WriteIds {
            path: path.to_path_buf(),
            device: device.to_string(),
            kept,
        })
    }

    /// Takes the next `count` counters, kept before any is used so none is
    /// used twice; returns the first.
    fn reserve(&mut self, count: u64) -> Result<u64> {
        let first = self.kept.last + 1;
        self.kept.last += count;
        write_replacing(&self.path, &serde_json::to_string(&self.kept)?)?;
        Ok(first)
    }

    fn id(&self, counter: u64) -> String {
        format!("{}-{}-{counter}", self.device, self.kept.random)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::EmbeddedAuthority;
    use crate::ledger::AgentRecord;

    fn hosting(root: &Path) -> EmbeddedAuthority {
        fs::write(root.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let fold = Place::new(root, &[0; 32])
            .fold("desk", root, crate::joined::Members::Every)
            .unwrap();
        EmbeddedAuthority::hosting(root, root, fold)
    }

    fn member(name: &str) -> AgentRecord {
        serde_json::from_value(json!({
            "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-19T00:00:00Z", "herd": "alpha",
        }))
        .unwrap()
    }

    fn queued_verbs(root: &Path) -> Vec<(String, String)> {
        let text = fs::read_to_string(root.join("authority/outbox/alpha.jsonl")).unwrap();
        let lines = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        let verb = |l: Value| {
            (
                l["body"]["verb"].to_string(),
                l["body"]["member"].to_string(),
            )
        };
        lines.map(verb).collect()
    }

    const NOW: SystemTime = SystemTime::UNIX_EPOCH;

    fn mailbox_entry(text: &str) -> crate::report::Entry {
        crate::report::Entry::new(
            NOW,
            crate::report::Body::report(crate::report::Kind::Done, text),
        )
    }

    #[test]
    fn a_restarted_sender_resumes_after_the_writes_acked_before_it() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        authority.ledger_mut().record(member("pr-7")).unwrap();
        Outbox::in_state(root.path())
            .queue(&authority, root.path(), None)
            .unwrap();
        assert!(Outbox::in_state(root.path()).send(&log, NOW).is_empty());

        authority
            .mailboxes()
            .append("pr-7", &mailbox_entry("merged"))
            .unwrap();
        let restarted = Outbox::in_state(root.path());
        restarted.queue(&authority, root.path(), None).unwrap();
        assert!(restarted.send(&log, NOW).is_empty());

        let ids = log.tried_ids();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_ne!(ids[0], ids[1]);
    }

    /// An outbox holding pr-7's `member_set` and then its `mailbox_append`.
    fn two_queued(root: &Path) -> Outbox {
        let mut authority = hosting(root);
        authority.ledger_mut().record(member("pr-7")).unwrap();
        let entry = mailbox_entry("merged");
        authority.mailboxes().append("pr-7", &entry).unwrap();
        let outbox = Outbox::in_state(root);
        outbox.queue(&authority, root, None).unwrap();
        outbox
    }

    #[test]
    fn a_herd_that_cant_be_read_is_named_and_queued_once_it_can_and_holds_up_no_other() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        authority.ledger_mut().record(member("pr-7")).unwrap();
        let bobby = AgentRecord {
            herd: Some("aardvark".into()),
            ..member("bobby")
        };
        authority.ledger_mut().record(bobby).unwrap();
        let mailbox = root.path().join("reports/bobby/mailbox.jsonl");
        fs::create_dir_all(&mailbox).unwrap();
        let outbox = Outbox::in_state(root.path());

        let pass = outbox.queue(&authority, root.path(), None).unwrap();
        assert_eq!(pass.in_step, BTreeSet::from(["alpha".to_string()]));
        let [failed] = &pass.failed[..] else {
            panic!("{:?}", pass.failed);
        };
        let failed = format!("{failed:#}");
        assert!(failed.starts_with("read aardvark's stores: "), "{failed}");
        assert_eq!(queued_verbs(root.path()).len(), 1);
        let unread = root.path().join("authority/outbox/aardvark.jsonl");
        assert!(!unread.exists());

        fs::remove_dir(&mailbox).unwrap();
        let pass = outbox.queue(&authority, root.path(), None).unwrap();
        assert!(pass.failed.is_empty(), "{:?}", pass.failed);
        assert!(fs::read_to_string(unread).unwrap().contains("bobby"));
        assert_eq!(queued_verbs(root.path()).len(), 1, "alpha queued again");
    }

    #[test]
    fn a_members_pane_on_another_session_is_queued_with_it_once() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        let mut own = member("pr-7");
        own.session_id = Some("own".into());
        authority.ledger_mut().record(own).unwrap();
        let agents = [Agent {
            name: Some("pr-7".into()),
            pane_id: "w1:p1".into(),
            tab_id: "w1:t1".into(),
            status: crate::herdr::AgentStatus::Blocked,
            session_id: Some("other".into()),
            launch_pending: false,
            cwd: None,
            title: None,
            display_agent: None,
        }];
        let outbox = Outbox::in_state(root.path());
        for agents in [Some(&agents[..]), None, Some(&agents[..])] {
            outbox.queue(&authority, root.path(), agents).unwrap();
        }

        let text = fs::read_to_string(root.path().join("authority/outbox/alpha.jsonl")).unwrap();
        let lines = text.lines().map(serde_json::from_str::<Value>);
        let bodies = lines.map(|line| line.unwrap()["body"].clone());
        let panes: Vec<Value> = bodies.filter(|b| b["verb"] == "pane_state").collect();
        let want = json!({
            "kind": "request", "verb": "pane_state", "member": "pr-7",
            "state": "blocked", "session": "other",
        });
        assert_eq!(panes, [want]);
    }

    #[test]
    fn a_write_refused_as_reused_is_dropped_and_listed_and_the_next_is_sent() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let reused = LogError::WriteIdReused("laptop-x-1".into());
        let log = crate::test_fakes::RefusingLog::new([reused]);

        let said = outbox.send(&log, NOW);
        let again = outbox.send(&log, NOW);

        let ids = log.tried_ids();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 1);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("write_id_reused"), "{said:?}");
        assert!(again.is_empty(), "{again:?}");
        let refused = outbox.refused();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].contains(&format!("{:?}", ids[0])), "{refused:?}");
        assert!(refused[0].contains("member_set"), "{refused:?}");
    }

    #[test]
    fn a_rate_limited_write_is_sent_again_under_its_id_once_retry_after_ms_has_passed() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let too_fast = LogError::RateLimited {
            write_id: "laptop-x-1".into(),
            retry_after_ms: 60_000,
        };
        let log = crate::test_fakes::RefusingLog::new([too_fast]);
        let at = |secs| NOW + Duration::from_secs(secs);

        let limited = outbox.send(&log, at(0));
        let early = outbox.send(&log, at(59));
        let tries_early = log.tried_ids().len();
        let after = outbox.send(&log, at(60));

        assert!(limited[0].contains("rate_limited"), "{limited:?}");
        assert_eq!(early, limited);
        assert_eq!(tries_early, 1);
        assert!(after.is_empty(), "{after:?}");
        let ids = log.tried_ids();
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert_eq!(ids[0], ids[1]);
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
    }

    #[test]
    fn a_write_turned_away_keeps_the_outbox_is_shown_and_goes_out_under_its_id_once_lifted() {
        let suspended = LogError::AccountSuspended {
            message: "ask support".into(),
        };
        let paused = LogError::ServicePaused {
            message: "ask support".into(),
            retry_after_ms: 60_000,
        };
        for refusal in [suspended, paused] {
            let root = tempfile::tempdir().unwrap();
            let outbox = two_queued(root.path());
            let queued = queued_verbs(root.path());
            let refusals = vec![refusal.clone(); 2];
            let log = crate::test_fakes::RefusingLog::new(refusals);
            let at = |secs| NOW + Duration::from_secs(secs);

            let refused = outbox.send(&log, at(0));
            let early = outbox.send(&log, at(59));
            let held = outbox.held();
            let kept = queued_verbs(root.path());
            let after = outbox.send(&log, at(60));

            assert_eq!(refused.len(), 1, "{refused:?}");
            assert!(refused[0].contains(&refusal.to_string()), "{refused:?}");
            assert_eq!(early, refused);
            assert_eq!(held.len(), 1, "{held:?}");
            assert!(held[0].contains(&refusal.to_string()), "{held:?}");
            assert_eq!(kept, queued);
            assert!(after.is_empty(), "{after:?}");
            let ids = log.tried_ids();
            assert_eq!(ids[0], ids[2], "{ids:?}");
            assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
            assert!(outbox.held().is_empty());
            assert!(outbox.refused().is_empty());
        }
    }

    #[test]
    fn a_write_first_refused_near_the_end_of_a_pause_is_sent_once_that_pause_is_over() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        // The answer that began the pause at 0, kept for all who ask before 60.
        let paused = LogError::ServicePaused {
            message: "ask support".into(),
            retry_after_ms: 60_000,
        };
        let log = crate::test_fakes::RefusingLog::new([paused]);
        let at = |secs| NOW + Duration::from_secs(secs);

        let refused = outbox.send(&log, at(59));
        let after = outbox.send(&log, at(60));

        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(after.is_empty(), "{after:?}");
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
        assert!(outbox.held().is_empty());
    }

    #[test]
    fn a_write_that_fails_otherwise_after_a_suspension_is_no_longer_shown_as_suspended() {
        for failure in [
            LogError::HostNotConnected("desktop".into()),
            LogError::HostOutOfDate("desktop".into()),
            LogError::Transport("timed out".into()),
            LogError::Undecodable("unexpected frame {}".into()),
            LogError::Internal("disk full".into()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let outbox = two_queued(root.path());
            let queued = queued_verbs(root.path());
            let suspended = LogError::AccountSuspended {
                message: "ask support".into(),
            };
            let log = crate::test_fakes::RefusingLog::new([suspended, failure.clone()]);

            outbox.send(&log, NOW);
            let held = outbox.held();
            let failed = outbox.send(&log, NOW);

            assert_eq!(held.len(), 1, "{held:?}");
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert!(failed[0].contains(&failure.to_string()), "{failed:?}");
            assert!(outbox.held().is_empty(), "{:?}", outbox.held());
            assert_eq!(queued_verbs(root.path()), queued);
        }
    }

    #[test]
    fn a_write_over_a_quota_holds_back_the_rest_is_shown_and_is_sent_once_accepted() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let over = LogError::QuotaExceeded {
            write_id: "laptop-x-1".into(),
            message: "events are capped at 64 KB".into(),
        };
        let log = crate::test_fakes::RefusingLog::new([over]);

        let refused = outbox.send(&log, NOW);
        let held = outbox.held();
        let accepted = outbox.send(&log, NOW);

        assert!(refused[0].contains("quota_exceeded"), "{refused:?}");
        assert_eq!(held.len(), 1, "{held:?}");
        let ids = log.tried_ids();
        assert!(held[0].contains(&format!("{:?}", ids[0])), "{held:?}");
        assert!(held[0].contains("events are capped at 64 KB"), "{held:?}");
        assert!(accepted.is_empty(), "{accepted:?}");
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert_eq!(ids[0], ids[1]);
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
        assert!(outbox.held().is_empty());
        assert!(outbox.refused().is_empty());
    }

    #[test]
    fn a_request_to_a_herd_with_no_log_is_dropped_and_listed_and_the_next_is_sent() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([LogError::UnknownHerd("alpha".into())]);

        let said = outbox.send(&log, NOW);
        let again = outbox.send(&log, NOW);

        assert_eq!(log.tried_ids().len(), 2);
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 1);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("(member_set) with unknown_herd"),
            "{said:?}"
        );
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(outbox.refused(), said);
    }

    #[test]
    fn only_the_writes_refused_for_want_of_a_log_are_forgotten_once_the_herd_has_one() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        log.refuse_after(1, LogError::UnknownHerd("alpha".into()));
        outbox.send(&log, NOW);
        answer(&log, 1, 2);
        outbox.send(&log, NOW);
        assert_eq!(outbox.refused().len(), 2, "{:?}", outbox.refused());

        restart(&outbox, root.path());
        outbox.send(&log, NOW);

        let refused = outbox.refused();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].contains("(member_set) with code 2"),
            "{refused:?}"
        );
        let sent = log.inner.read_after("alpha", 0).unwrap();
        let requests = sent.iter().filter(|e| e.body["kind"] == "request");
        let verbs: Vec<&str> = requests.filter_map(|e| e.body["verb"].as_str()).collect();
        assert_eq!(verbs, ["member_set", "mailbox_append"]);
    }

    fn done(request: u64, code: i64, device: &str) -> Value {
        json!({
            "kind": "request.done", "request": request, "verb": "member_set", "code": code,
            "message": "refused: pr-7's record names another host",
            "actor": {"person": "p-owner", "device": device},
        })
    }

    #[test]
    fn a_write_the_host_answers_with_code_2_is_listed_once_and_another_devices_answer_is_not() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        assert!(outbox.send(&log, NOW).is_empty());

        log.inner
            .append("alpha", "phone-done-1", done(1, 2, "phone"))
            .unwrap();
        let unanswered = outbox.send(&log, NOW);
        log.inner
            .append("alpha", "authority:done-1", done(1, 2, "desk"))
            .unwrap();
        log.inner
            .append("alpha", "authority:done-2", done(2, 0, "desk"))
            .unwrap();
        let answered = outbox.send(&log, NOW);
        let again = outbox.send(&log, NOW);

        assert!(unanswered.is_empty(), "{unanswered:?}");
        assert_eq!(answered.len(), 1, "{answered:?}");
        assert!(answered[0].contains("member_set"), "{answered:?}");
        assert!(answered[0].contains("names another host"), "{answered:?}");
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(outbox.refused(), answered);
    }

    #[test]
    fn a_refusal_read_before_its_host_first_published_the_herd_is_listed_once_it_has() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        assert!(outbox.send(&log, NOW).is_empty());

        let append = |id: &str, body: Value| log.inner.append("alpha", id, body).unwrap();
        append("tower-done-1", done(1, 2, "tower"));
        let before = outbox.send(&log, NOW);
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        append("tower-sync-4", defined);
        let after = outbox.send(&log, NOW);
        let again = outbox.send(&log, NOW);

        assert!(before.is_empty(), "{before:?}");
        assert_eq!(after.len(), 1, "{after:?}");
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn an_outbox_lost_under_its_cursor_is_sent_from_its_new_start() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        assert!(outbox.send(&log, NOW).is_empty());
        fs::remove_file(root.path().join("authority/outbox/alpha.jsonl")).unwrap();

        let authority = hosting(root.path());
        let entry = mailbox_entry("rebased");
        authority.mailboxes().append("pr-7", &entry).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        let sent = outbox.send(&log, NOW);

        assert!(sent.is_empty(), "{sent:?}");
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 3);
    }

    #[test]
    fn a_write_whose_ack_was_lost_is_still_listed_once_when_its_host_refuses_it() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        assert!(outbox.send(&log, NOW).is_empty());
        // As a crash before the cursor was saved leaves it.
        let cursor = root.path().join("authority/outbox/alpha.sent");
        fs::remove_file(&cursor).unwrap();
        log.inner
            .append("alpha", "authority:done-1", done(1, 2, "desk"))
            .unwrap();

        let resent = outbox.send(&log, NOW);
        fs::remove_file(&cursor).unwrap();
        let replayed = outbox.send(&log, NOW);

        assert_eq!(resent.len(), 1, "{resent:?}");
        assert!(resent[0].contains("names another host"), "{resent:?}");
        assert!(replayed.is_empty(), "{replayed:?}");
        assert_eq!(outbox.refused(), resent);
    }

    #[test]
    fn a_rebase_on_a_cut_mailbox_queues_only_the_entries_the_authority_lacks() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        authority.ledger_mut().record(member("pr-7")).unwrap();
        for n in 0..510 {
            let entry = mailbox_entry(&n.to_string());
            authority.mailboxes().append("pr-7", &entry).unwrap();
        }
        let observer = herd_state::Observer::new(&authority, root.path()).unwrap();
        let held = observer.observe("alpha", &mut Default::default()).unwrap();
        let mut state = Value::Null;
        for body in herd_state::diff(&Value::Null, &held) {
            let write_id = String::new();
            herd_state::fold(
                &mut state,
                &Event {
                    seq: 1,
                    write_id,
                    body,
                },
            );
        }
        assert_eq!(state["mailbox_cuts"]["pr-7"]["start"], 10);
        let synced = Synced {
            cursor: 1,
            state,
            publisher: None,
            self_hosted: false,
        };
        let outbox = Outbox::in_state(root.path());

        outbox
            .rebase(&BTreeMap::from([("alpha".into(), synced)]), "laptop")
            .unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        assert!(!root.path().join("authority/outbox/alpha.jsonl").exists());

        authority
            .mailboxes()
            .append("pr-7", &mailbox_entry("510"))
            .unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        let append = ("\"mailbox_append\"".to_string(), "\"pr-7\"".to_string());
        assert_eq!(queued_verbs(root.path()), [append]);
    }

    #[test]
    fn a_rebase_keeps_the_writes_still_unsent_or_unanswered_and_queues_what_the_host_lost() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let authority = hosting(root.path());
        let lost = BTreeMap::from([(
            "alpha".to_string(),
            Synced {
                cursor: 0,
                state: herd_state::empty(),
                publisher: None,
                self_hosted: false,
            },
        )]);
        let queued_lines = || queued_verbs(root.path()).len();
        let unreachable = LogError::Transport("timed out".into());
        let log = crate::test_fakes::RefusingLog::new([unreachable]);

        outbox.send(&log, NOW);
        outbox.rebase(&lost, "laptop").unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        let while_unsent = queued_lines();
        outbox.send(&log, NOW);
        outbox.rebase(&lost, "laptop").unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        let while_unanswered = queued_lines();
        log.inner
            .append("alpha", "authority:done-1", done(1, 0, "desk"))
            .unwrap();
        log.inner
            .append("alpha", "authority:done-2", done(2, 0, "desk"))
            .unwrap();
        outbox.send(&log, NOW);
        outbox.rebase(&lost, "laptop").unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();

        assert_eq!((while_unsent, while_unanswered), (2, 2));
        let verbs: Vec<String> = queued_verbs(root.path())
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(verbs, ["\"member_set\"", "\"mailbox_append\""]);
    }

    #[test]
    fn a_held_write_later_refused_for_good_is_no_longer_shown_as_held() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let over = LogError::QuotaExceeded {
            write_id: "laptop-x-1".into(),
            message: "capped".into(),
        };
        let reused = LogError::WriteIdReused("laptop-x-1".into());
        let unreachable = LogError::Transport("timed out".into());
        let log = crate::test_fakes::RefusingLog::new([over, reused, unreachable]);

        outbox.send(&log, NOW);
        outbox.send(&log, NOW);

        assert!(outbox.held().is_empty(), "{:?}", outbox.held());
        assert_eq!(outbox.refused().len(), 1);
    }

    #[test]
    fn writes_refused_while_the_herds_host_is_away_are_sent_once_it_is_back() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let away = LogError::HostNotConnected("alices".into());
        let log = crate::test_fakes::RefusingLog::new([away]);

        let while_away = outbox.send(&log, NOW);
        let once_back = outbox.send(&log, NOW);

        assert_eq!(while_away.len(), 1, "{while_away:?}");
        assert!(while_away[0].contains("host alices is not connected"));
        assert!(once_back.is_empty(), "{once_back:?}");
        assert!(outbox.refused().is_empty(), "{:?}", outbox.refused());
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
    }

    #[test]
    fn a_cursor_that_does_not_parse_replays_the_outbox() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        assert!(outbox.send(&log, NOW).is_empty());
        fs::write(root.path().join("authority/outbox/alpha.sent"), "{\"lin").unwrap();

        let replayed = outbox.send(&log, NOW);

        assert!(replayed.is_empty(), "{replayed:?}");
        assert_eq!(log.tried_ids().len(), 4);
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
    }

    #[test]
    fn replaying_a_sent_outbox_from_its_start_appends_nothing() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        assert!(outbox.send(&log, NOW).is_empty());

        fs::remove_file(root.path().join("authority/outbox/alpha.sent")).unwrap();
        let replayed = outbox.send(&log, NOW);

        assert!(replayed.is_empty(), "{replayed:?}");
        assert_eq!(log.tried_ids().len(), 4);
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 2);
    }

    #[test]
    fn a_member_gone_from_the_ledger_is_queued_as_removed_once() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        let outbox = Outbox::in_state(root.path());
        authority.ledger_mut().record(member("pr-7")).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();

        authority.ledger_mut().remove("pr-7").unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();

        let set = ("\"member_set\"".to_string(), "\"pr-7\"".to_string());
        let removed = ("\"member_removed\"".to_string(), "\"pr-7\"".to_string());
        assert_eq!(queued_verbs(root.path()), [set, removed]);
    }

    #[test]
    fn a_handoff_set_aside_is_queued_as_its_host_verb() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        let outbox = Outbox::in_state(root.path());
        authority.ledger_mut().record(member("pr-7")).unwrap();
        let path = crate::handoff::path(root.path(), "pr-7");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "at step 3").unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();

        let handoff = authority.handoffs().find("pr-7").unwrap();
        authority.handoffs().set_aside("pr-7", &handoff).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();

        let verbs: Vec<String> = queued_verbs(root.path())
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(
            verbs,
            [
                "\"member_set\"",
                "\"handoff_written\"",
                "\"handoff_set_aside\""
            ]
        );
    }

    #[test]
    fn a_line_cut_short_by_a_crash_is_dropped_before_the_next_append() {
        let root = tempfile::tempdir().unwrap();
        let mut authority = hosting(root.path());
        let outbox = Outbox::in_state(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        authority.ledger_mut().record(member("pr-7")).unwrap();
        fs::create_dir_all(root.path().join("authority/outbox")).unwrap();
        fs::write(
            root.path().join("authority/outbox/alpha.jsonl"),
            r#"{"write_id": "laptop-0-1", "bo"#,
        )
        .unwrap();

        outbox.queue(&authority, root.path(), None).unwrap();

        let set = ("\"member_set\"".to_string(), "\"pr-7\"".to_string());
        assert_eq!(queued_verbs(root.path()), [set]);
        assert!(outbox.send(&log, NOW).is_empty());
    }

    fn lacking_pr_7() -> BTreeMap<String, Synced> {
        let synced = Synced {
            cursor: 0,
            state: herd_state::empty(),
            publisher: None,
            self_hosted: false,
        };
        BTreeMap::from([("alpha".to_string(), synced)])
    }

    fn answer(log: &crate::test_fakes::RefusingLog, request: u64, code: i64) {
        let id = format!("authority:done-{request}");
        let done = done(request, code, "desk");
        log.inner.append("alpha", &id, done).unwrap();
    }

    fn restart(outbox: &Outbox, root: &Path) {
        outbox.rebase(&lacking_pr_7(), "laptop").unwrap();
        outbox.queue(&hosting(root), root, None).unwrap();
    }

    fn cursor(root: &Path) -> Sent {
        Sent::load(&root.join("authority/outbox/alpha.sent")).unwrap()
    }

    #[test]
    fn a_restart_does_not_queue_a_refused_write_or_one_in_flight_behind_it_again() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 1, 2);
        outbox.send(&log, NOW);

        restart(&outbox, root.path());
        outbox.send(&log, NOW);
        let while_append_in_flight = log.tried_ids().len();
        answer(&log, 2, 2);
        outbox.send(&log, NOW);
        restart(&outbox, root.path());
        outbox.send(&log, NOW);

        assert_eq!(while_append_in_flight, 2);
        assert_eq!(log.tried_ids().len(), 2);
        assert_eq!(outbox.refused().len(), 2, "{:?}", outbox.refused());
    }

    #[test]
    fn a_restart_queues_neither_of_two_refused_reports_of_one_member_again() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let authority = hosting(root.path());
        let entry = mailbox_entry("rebased");
        authority.mailboxes().append("pr-7", &entry).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        for request in 1..=3 {
            answer(&log, request, 2);
        }
        outbox.send(&log, NOW);

        restart(&outbox, root.path());
        outbox.send(&log, NOW);

        assert_eq!(log.tried_ids().len(), 3);
    }

    #[test]
    fn a_restart_queues_a_refused_write_again_once_its_refused_file_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 1, 2);
        answer(&log, 2, 2);
        outbox.send(&log, NOW);
        fs::remove_file(root.path().join("authority/outbox/alpha.refused")).unwrap();

        restart(&outbox, root.path());
        outbox.send(&log, NOW);

        assert_eq!(log.tried_ids().len(), 4);
    }

    #[test]
    fn a_restart_queues_a_write_refused_as_reused_again_under_a_new_id() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let reused = LogError::WriteIdReused("laptop-x-1".into());
        let log = crate::test_fakes::RefusingLog::new([reused]);
        outbox.send(&log, NOW);

        restart(&outbox, root.path());
        outbox.send(&log, NOW);

        let ids = log.tried_ids();
        assert!(ids.len() > 2, "{ids:?}");
        assert!(!ids[..2].contains(&ids[2]), "{ids:?}");
    }

    #[test]
    fn a_restart_leaves_out_a_refused_write_that_a_later_one_replaced() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 1, 2);
        answer(&log, 2, 0);
        outbox.send(&log, NOW);
        hosting(root.path()).ledger_mut().remove("pr-7").unwrap();
        outbox
            .queue(&hosting(root.path()), root.path(), None)
            .unwrap();
        outbox.send(&log, NOW);
        let removal = log
            .inner
            .read_after("alpha", 0)
            .unwrap()
            .last()
            .unwrap()
            .seq;
        answer(&log, removal, 0);
        outbox.send(&log, NOW);

        restart(&outbox, root.path());
        outbox.send(&log, NOW);

        assert_eq!(log.tried_ids().len(), 3);
    }

    #[test]
    fn a_refusal_that_could_not_be_listed_is_listed_by_a_later_pass() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 1, 2);
        answer(&log, 2, 0);
        let refused = root.path().join("authority/outbox/alpha.refused");
        fs::create_dir(&refused).unwrap();

        let unlisted = outbox.send(&log, NOW);
        fs::remove_dir(&refused).unwrap();
        let listed = outbox.send(&log, NOW);

        let id = &log.tried_ids()[0];
        assert_eq!(unlisted.len(), 1, "{unlisted:?}");
        assert!(unlisted[0].contains(&format!("{id:?}")), "{unlisted:?}");
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(outbox.refused(), listed);
        assert!(cursor(root.path()).awaiting.is_empty());
    }

    #[test]
    fn writes_whose_answers_were_compacted_away_are_no_longer_awaited() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 1, 0);
        log.compact("alpha", 3).unwrap();

        let said = outbox.send(&log, NOW);

        assert!(said.is_empty(), "{said:?}");
        assert!(cursor(root.path()).awaiting.is_empty());
    }

    #[test]
    fn a_request_compacted_once_read_past_is_awaited_until_its_host_answers_it() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        log.compact("alpha", 2).unwrap();
        outbox.send(&log, NOW);
        answer(&log, 1, 2);

        let said = outbox.send(&log, NOW);

        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(outbox.refused(), said);
    }

    #[test]
    fn a_refusal_after_a_compaction_past_what_was_read_is_listed_only_once_a_restart_resends_it() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        let unrelated = json!({"kind": "pane.state", "member": "lh-1", "state": "idle"});
        log.inner
            .append("alpha", "authority:sync-1", unrelated)
            .unwrap();
        log.compact("alpha", 3).unwrap();
        outbox.send(&log, NOW);
        let awaited_once_compacted = cursor(root.path()).awaiting.len();
        answer(&log, 1, 2);
        answer(&log, 2, 0);

        let answered_late = outbox.send(&log, NOW);
        restart(&outbox, root.path());
        outbox.send(&log, NOW);
        let resent: Vec<u64> = cursor(root.path()).awaiting.into_keys().collect();
        answer(&log, resent[0], 2);
        let answered_again = outbox.send(&log, NOW);

        assert_eq!(awaited_once_compacted, 0);
        assert!(answered_late.is_empty(), "{answered_late:?}");
        assert_eq!(answered_again.len(), 1, "{answered_again:?}");
        assert!(answered_again[0].contains("member_set"));
        assert_eq!(outbox.refused(), answered_again);
    }

    #[test]
    fn a_refusal_compaction_left_in_the_log_is_listed_though_its_request_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        let unrelated = json!({"kind": "pane.state", "member": "lh-1", "state": "idle"});
        log.inner
            .append("alpha", "authority:sync-1", unrelated)
            .unwrap();
        answer(&log, 1, 2);
        log.compact("alpha", 3).unwrap();

        let said = outbox.send(&log, NOW);

        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(outbox.refused(), said);
        assert!(cursor(root.path()).awaiting.is_empty());
    }

    #[test]
    fn the_outbox_keeps_only_the_writes_from_the_first_unanswered_one_on() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 1, 0);
        outbox.send(&log, NOW);
        let while_one_awaits = queued_verbs(root.path());
        answer(&log, 2, 0);
        outbox.send(&log, NOW);
        let once_answered = queued_verbs(root.path());

        let entry = mailbox_entry("rebased");
        let authority = hosting(root.path());
        authority.mailboxes().append("pr-7", &entry).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();
        let said = outbox.send(&log, NOW);

        let append = ("\"mailbox_append\"".to_string(), "\"pr-7\"".to_string());
        assert_eq!(while_one_awaits, [append]);
        assert_eq!(once_answered, []);
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(log.tried_ids().len(), 3);
    }

    #[test]
    fn a_write_never_answered_holds_back_the_trim_of_the_answered_ones_behind_it() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        answer(&log, 2, 0);

        outbox.send(&log, NOW);

        assert_eq!(queued_verbs(root.path()).len(), 2);
    }

    #[test]
    fn a_crash_between_trimming_the_outbox_and_saving_its_cursor_loses_no_write() {
        let root = tempfile::tempdir().unwrap();
        let outbox = two_queued(root.path());
        let log = crate::test_fakes::RefusingLog::new([]);
        outbox.send(&log, NOW);
        let saved = root.path().join("authority/outbox/alpha.sent");
        let before_trim = fs::read_to_string(&saved).unwrap();
        answer(&log, 1, 0);
        outbox.send(&log, NOW);
        fs::write(&saved, before_trim).unwrap();
        let entry = mailbox_entry("rebased");
        let authority = hosting(root.path());
        authority.mailboxes().append("pr-7", &entry).unwrap();
        outbox.queue(&authority, root.path(), None).unwrap();

        let said = outbox.send(&log, NOW);

        assert!(said.is_empty(), "{said:?}");
        let events = log.inner.read_after("alpha", 0).unwrap();
        let requests = events.iter().filter(|e| e.body["kind"] == "request");
        assert_eq!(requests.count(), 3);
    }
}
