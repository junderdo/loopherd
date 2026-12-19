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

use super::requests::{RATE_LIMITED_MIN_WAIT, answered, publisher_of};
use crate::authority::Authority;
use crate::herd_log::{Appended, Event, HerdLog, LogError};
use crate::herd_state;
use crate::herdr::Agent;
use crate::joined::{Synced, write_replacing};
use crate::lock::{self, Lock};

/// `$STATE/authority/outbox/`: per herd, `<herd>.jsonl` holds the queued
/// writes and `<herd>.queued` the state they bring the authority to.
pub struct Outbox {
    dir: PathBuf,
}

impl Outbox {
    pub fn in_state(state: &Path) -> Self {
        Outbox {
            dir: state.join("authority").join("outbox"),
        }
    }

    /// Queues the host verbs that bring each herd's members hosted here, as
    /// last queued, in step with `authority`'s stores. Pane states come from
    /// `agents`, herdr's answer; with `None` they stay as last queued.
    pub fn queue(
        &self,
        authority: &dyn Authority,
        home: &Path,
        agents: Option<&[Agent]>,
    ) -> Result<()> {
        let ledger = authority.ledger();
        let label = ledger.host().context("this machine has no host label")?;
        let _held = self.lock()?;
        let entries = ledger.entries()?;
        let mut herds: BTreeSet<String> = entries
            .values()
            .filter(|r| r.host.as_deref() == Some(label))
            .filter_map(|r| r.herd.clone())
            .collect();
        // A herd whose members here all left the ledger still owes their removal.
        herds.extend(self.herds_with(".queued")?);
        let mut ids = WriteIds::load(&self.dir.join("ids.json"), label)?;
        for herd in &herds {
            let shadow = self.dir.join(format!("{herd}.queued"));
            let queued = fs::read_to_string(&shadow)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or(Value::Null);
            let observed = herd_state::observe(authority, herd, home)
                .with_context(|| format!("read {herd}'s stores"))?;
            let mut own = own_members(&observed, label);
            super::mirror::add_panes(&mut own, &queued, agents, Some(label));
            let verbs: Vec<Value> = herd_state::diff(&queued, &own)
                .into_iter()
                .filter_map(host_verb)
                .collect();
            if !verbs.is_empty() {
                let first = ids.reserve(verbs.len() as u64)?;
                let lines: String = (first..)
                    .zip(verbs)
                    .map(|(n, body)| format!("{}\n", json!({"write_id": ids.id(n), "body": body})))
                    .collect();
                self.append(herd, &lines)?;
            }
            if own != queued {
                write_replacing(&shadow, &serde_json::to_string(&own)?)?;
            }
        }
        Ok(())
    }

    /// Takes what `folds`, the authority's herds, hold of `label`'s members
    /// as what was last queued, so the next [`Outbox::queue`] queues what the
    /// authority lacks. A write still unsent is queued again, which applies once.
    pub fn rebase(&self, folds: &BTreeMap<String, Synced>, label: &str) -> Result<()> {
        let _held = self.lock()?;
        let queued = self.herds_with(".queued").unwrap_or_default();
        for (herd, synced) in folds {
            let fold = &synced.state;
            let mut known = own_members(fold, label);
            super::mirror::add_panes(&mut known, fold, None, Some(label));
            let shadow = self.dir.join(format!("{herd}.queued"));
            if queued.contains(herd) || known != herd_state::empty() {
                write_replacing(&shadow, &serde_json::to_string(&known)?)?;
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<Lock> {
        fs::create_dir_all(&self.dir).with_context(|| format!("create {}", self.dir.display()))?;
        let lock = self.dir.join(".lock");
        let file = lock::open(&lock).with_context(|| format!("open {}", lock.display()))?;
        Lock::wait(file, lock::BRIEF).with_context(|| format!("lock {}", lock.display()))
    }

    /// Sends each herd's queued writes after its `<herd>.sent` cursor, one at
    /// a time and in order, advancing the cursor on each ack; a duplicate
    /// counts as sent. A write that fails stops its herd until the next call;
    /// returns why, one line per herd.
    pub fn send(&self, log: &dyn HerdLog, now: SystemTime) -> Vec<String> {
        let herds = match self.herds_with(".jsonl") {
            Err(_) if !self.dir.exists() => vec![],
            Err(e) => return vec![format!("{e:#}")],
            Ok(herds) => herds,
        };
        let mut failed = vec![];
        for herd in herds {
            match self.send_herd(log, &herd, now) {
                Ok(dropped) => failed.extend(dropped),
                Err(e) => failed.push(format!("send {herd}'s queued writes: {e:#}")),
            }
        }
        failed
    }

    fn send_herd(&self, log: &dyn HerdLog, herd: &str, now: SystemTime) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Queued {
            write_id: String,
            body: Value,
        }
        let path = self.dir.join(format!("{herd}.jsonl"));
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let cursor = self.dir.join(format!("{herd}.sent"));
        let mut sent = Sent::load(&cursor)?;
        let mut dropped = vec![];
        match self.refusals_answered(log, herd, &mut sent, now) {
            Ok(refusals) => {
                for refused in refusals {
                    dropped.push(refused.line());
                    self.keep_refused(herd, &refused)?;
                }
                sent.save(&cursor)?;
            }
            // Sending goes on; the answers are read again next pass.
            Err(e) => dropped.push(format!("{e:#}")),
        }
        if let Some(held) = sent.held.as_ref().filter(|held| held.waits_at(now)) {
            bail!("{}", held.why);
        }
        // A line still being written has no newline yet.
        let lines = text.split_inclusive('\n').filter(|l| l.ends_with('\n'));
        for line in lines.skip(sent.lines) {
            let Queued { write_id, body } = serde_json::from_str(line)
                .with_context(|| format!("parse line {} of {}", sent.lines + 1, path.display()))?;
            let verb = body["verb"].as_str().unwrap_or_default().to_string();
            match log.append(herd, &write_id, body) {
                Ok(appended) => {
                    sent.held = None;
                    // A duplicate was awaited when it was first sent.
                    if let Appended::New(seq) = appended {
                        sent.awaiting.insert(seq, Awaited { write_id, verb });
                    }
                }
                Err(e @ (LogError::Transport(_) | LogError::Internal(_))) => {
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
                        let (code, message) = (refusal.code(), refusal.to_string());
                        let refused = Refused::new(herd, &write_id, &verb, code, &message, now);
                        dropped.push(refused.line());
                        self.keep_refused(herd, &refused)?;
                    }
                },
            }
            sent.lines += 1;
            sent.save(&cursor)?;
        }
        Ok(dropped)
    }

    /// The writes in `sent.awaiting` the herd's host has answered, dropped
    /// from it, and those it refused with code 2.
    fn refusals_answered(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        sent: &mut Sent,
        now: SystemTime,
    ) -> Result<Vec<Refused>> {
        if sent.awaiting.is_empty() {
            return Ok(vec![]);
        }
        let events = match log.read_after(herd, sent.answers_read) {
            Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
            read => read,
        }
        .with_context(|| format!("read {herd}'s answers"))?;
        let awaited = |e: &&Event| {
            let request = e.body["request"].as_u64();
            e.body["kind"] == "request.done"
                && request.is_some_and(|r| sent.awaiting.contains_key(&r))
        };
        let answers: Vec<&Event> = events.iter().filter(awaited).collect();
        let mut refused = vec![];
        if !answers.is_empty() {
            let host = publisher_of(log, herd).with_context(|| format!("read {herd}'s host"))?;
            for answer in answers {
                let Some(request) = answered(answer, &host) else {
                    continue;
                };
                let Some(Awaited { write_id, verb }) = sent.awaiting.remove(&request) else {
                    continue;
                };
                if answer.body["code"] == 2 {
                    let message = answer.body["message"].as_str().unwrap_or_default();
                    refused.push(Refused::new(herd, &write_id, &verb, "code 2", message, now));
                }
            }
        }
        if let Some(last) = events.last() {
            sent.answers_read = last.seq;
        }
        Ok(refused)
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
        let read = |herd: &String| fs::read_to_string(self.dir.join(format!("{herd}.refused")));
        let texts: Vec<String> = herds.iter().filter_map(|herd| read(herd).ok()).collect();
        let lines = texts.iter().flat_map(|text| text.lines());
        lines
            .filter_map(|line| serde_json::from_str::<Refused>(line).ok())
            .map(|refused| refused.line())
            .collect()
    }

    fn keep_refused(&self, herd: &str, refused: &Refused) -> Result<()> {
        let path = self.dir.join(format!("{herd}.refused"));
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        writeln!(file, "{}", serde_json::to_string(refused)?)
            .with_context(|| format!("write {}", path.display()))
    }

    fn herds_with(&self, suffix: &str) -> Result<Vec<String>> {
        let listed =
            fs::read_dir(&self.dir).with_context(|| format!("read {}", self.dir.display()))?;
        let mut herds = vec![];
        for entry in listed {
            let name = entry?.file_name().to_string_lossy().to_string();
            if let Some(herd) = name.strip_suffix(suffix) {
                herds.push(herd.to_string());
            }
        }
        Ok(herds)
    }

    fn append(&self, herd: &str, lines: &str) -> Result<()> {
        let path = self.dir.join(format!("{herd}.jsonl"));
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.write_all(lines.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("write {}", path.display()))
    }
}

/// `observed`'s stores of the members whose record names `label` as their host.
fn own_members(observed: &Value, label: &str) -> Value {
    let mut own = herd_state::empty();
    let members = observed["ledger"].as_object().into_iter().flatten();
    for (name, _) in members.filter(|(_, record)| record["host"] == label) {
        for store in ["ledger", "mailboxes", "marks", "handoffs"] {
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
    code: String,
    message: String,
}

impl Refused {
    fn new(
        herd: &str,
        write_id: &str,
        verb: &str,
        code: &str,
        message: &str,
        at: SystemTime,
    ) -> Refused {
        Refused {
            herd: herd.into(),
            at: humantime::format_rfc3339_seconds(at).to_string(),
            write_id: write_id.into(),
            verb: verb.into(),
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
        } = self;
        format!(
            "herd {herd}, {at}: the authority refused queued write {write_id:?} ({verb}) with {code}, so it was dropped: {message}"
        )
    }
}

/// `<herd>.sent`: how far `loopherd host` has sent the herd's outbox.
#[derive(Default, Serialize, Deserialize)]
struct Sent {
    /// The outbox's lines the authority has acked or refused for good, from its start.
    lines: usize,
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
    /// `rate_limited` or `quota_exceeded`. `None` for a refusal for good.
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
    fn load(path: &Path) -> Result<Sent> {
        match fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Sent::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_replacing(path, &serde_json::to_string(self)?)
    }
}

/// The request writing the change `event` folds in, for an event a member's
/// host writes; `None` for the rest, which the herd's host writes.
fn host_verb(mut event: Value) -> Option<Value> {
    let verb = match event["kind"].as_str()? {
        "ledger.member_set" => "member_set",
        "ledger.member_removed" => "member_removed",
        "mailbox.appended" => "mailbox_append",
        "marks.set" => "mark_set",
        "marks.removed" => "mark_removed",
        "handoff.written" => "handoff_written",
        "pane.state" => "pane_state",
        _ => return None,
    };
    event["kind"] = json!("request");
    event["verb"] = json!(verb);
    Some(event)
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
    use crate::joined::Place;
    use crate::ledger::AgentRecord;

    fn hosting(root: &Path) -> EmbeddedAuthority {
        fs::write(root.join("config.toml"), "host = \"laptop\"\n").unwrap();
        let fold = Place::new(root, &[0; 32]).fold("desk", root).unwrap();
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
}
