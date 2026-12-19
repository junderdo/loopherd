//! A joined machine's outbox: its own members' writes, queued as host verbs
//! for `loopherd host` to send to the authority in order (D328).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::authority::Authority;
use crate::herd_log::HerdLog;
use crate::herd_state;
use crate::herdr::Agent;
use crate::joined::write_replacing;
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
        fs::create_dir_all(&self.dir).with_context(|| format!("create {}", self.dir.display()))?;
        let lock = self.dir.join(".lock");
        let file = lock::open(&lock).with_context(|| format!("open {}", lock.display()))?;
        let _held =
            Lock::wait(file, lock::BRIEF).with_context(|| format!("lock {}", lock.display()))?;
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

    /// Sends each herd's queued writes after its first `sent[herd]`, one at a
    /// time and in order; a duplicate counts as sent. A write that fails
    /// stops its herd until the next call; returns why, one line per herd.
    pub fn send(&self, log: &dyn HerdLog, sent: &mut BTreeMap<String, usize>) -> Vec<String> {
        let herds = match self.herds_with(".jsonl") {
            Err(_) if !self.dir.exists() => vec![],
            Err(e) => return vec![format!("{e:#}")],
            Ok(herds) => herds,
        };
        let mut failed = vec![];
        for herd in herds {
            let done = sent.entry(herd.clone()).or_default();
            if let Err(e) = self.send_herd(log, &herd, done) {
                failed.push(format!("send {herd}'s queued writes: {e:#}"));
            }
        }
        failed
    }

    fn send_herd(&self, log: &dyn HerdLog, herd: &str, done: &mut usize) -> Result<()> {
        #[derive(Deserialize)]
        struct Queued {
            write_id: String,
            body: Value,
        }
        let path = self.dir.join(format!("{herd}.jsonl"));
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        // A line still being written has no newline yet.
        let lines = text.split_inclusive('\n').filter(|l| l.ends_with('\n'));
        for line in lines.skip(*done) {
            let queued: Queued = serde_json::from_str(line)
                .with_context(|| format!("parse line {} of {}", *done + 1, path.display()))?;
            log.append(herd, &queued.write_id, queued.body)
                .with_context(|| format!("write {}", queued.write_id))?;
            *done += 1;
        }
        Ok(())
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
