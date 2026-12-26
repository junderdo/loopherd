//! The herds this machine shares: those of its own it publishes to the
//! authority it joined, one by one, by `config.toml`'s `[shared]` (D508).

pub mod command;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::config::{AuthoritySetting, Share};
use crate::lock::Lock;
use crate::report::Marks;

/// What this machine shares through one pairing, read again whenever asked.
#[derive(Clone)]
pub struct Sharing {
    pub config_dir: PathBuf,
    pub state: PathBuf,
    /// The authority the herds go to.
    pub url: String,
    /// Tells that authority's place on this machine apart.
    pub key: [u8; 32],
    /// The device this machine publishes as there.
    pub device: String,
}

impl Sharing {
    /// `[shared]` as it is now. Fails, so that nothing is published, while
    /// `config.toml` can't be read or names another authority, and once this
    /// machine is paired as another device.
    pub fn now(&self) -> Result<BTreeMap<String, Share>> {
        let config = self.config_dir.join("config.toml");
        let file = crate::config::read(&config)?;
        match file.authority {
            Some(AuthoritySetting::Joined(url)) if url == self.url => {}
            _ => bail!(
                "{} no longer joins {}; restart `loopherd host`",
                config.display(),
                self.url
            ),
        }
        if let Some(device) = crate::serve::paired_device(&self.config_dir)
            && device != self.device
        {
            bail!(
                "this machine is paired as {device} now, not {}; restart `loopherd host`",
                self.device
            );
        }
        Ok(file.shared)
    }

    /// Held for each write of a shared herd's state, so `loopherd host` and a
    /// command publishing one herd never number their events alike.
    pub fn publishing(&self) -> Result<Lock> {
        let path = self.state.join("authority").join("publish.lock");
        let dir = path.parent().unwrap_or(&self.state);
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }
}

/// `$STATE/authority/host.json`: what the running `loopherd host` shares
/// through, for a command that needs it to. Removed when this drops.
pub struct HostFile(PathBuf);

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct Told {
    pid: u32,
    url: String,
    device: String,
}

impl HostFile {
    pub fn write(sharing: &Sharing) -> Result<HostFile> {
        let path = host_file(&sharing.state);
        let told = Told {
            pid: std::process::id(),
            url: sharing.url.clone(),
            device: sharing.device.clone(),
        };
        crate::joined::write_replacing(&path, &serde_json::to_string(&told)?)?;
        Ok(HostFile(path))
    }
}

impl Drop for HostFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn host_file(state: &Path) -> PathBuf {
    state.join("authority").join("host.json")
}

/// Fails, saying how to fix it, unless a `loopherd host` runs that publishes
/// what `sharing` lists.
pub fn refuse_without_host(sharing: &Sharing) -> Result<()> {
    if !crate::host_loop::host_running(&sharing.state)? {
        bail!(
            "no `loopherd host` runs here, which publishes a shared herd; start it and keep it \
             running, then run this again"
        );
    }
    let holder = crate::lock::live_holder(&crate::host_loop::host_lock_path(&sharing.state));
    let told: Option<Told> = std::fs::read_to_string(host_file(&sharing.state))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    let shares = told.is_some_and(|told| {
        told.url == sharing.url
            && told.device == sharing.device
            && holder.is_none_or(|pid| pid == told.pid)
    });
    if !shares {
        bail!(
            "the `loopherd host` that runs here is an older one, or was started before this \
             machine joined {}; restart it, then run this again",
            sharing.url
        );
    }
    Ok(())
}

/// Takes out of `observed`, `herd`'s stores in the fold's shape, what stays
/// on this machine: with a time, what had ended before `share`; always, what
/// other herds left under a name `herd` uses since, in its earlier runs,
/// mailbox, marks and handoff. What `folded`, its log's state, holds already
/// stays, so nothing published is ever taken back.
pub fn cut(
    observed: &mut Value,
    folded: &Value,
    herd: &str,
    share: Share,
    here: Option<&str>,
    marks: &dyn Marks,
) -> Result<()> {
    let ended = |run: &Value| match share {
        Share::Whole => false,
        // A run without its time ended before retiring recorded one.
        Share::Since(since) => {
            run["retired"] == true && time(&run["retired_at"]).is_none_or(|at| at < since)
        }
    };
    for name in names(&observed["ledger"]) {
        let held = &folded["ledger"][&name];
        let record = observed["ledger"][&name].clone();
        if held.is_null() && ended(&record) {
            for store in ["ledger", "mailboxes", "marks", "handoffs"] {
                remove(&mut observed[store], &name);
            }
            continue;
        }
        let published = |run: &Value| {
            let is = |other: &Value| other["created"] == run["created"];
            !held.is_null() && (is(held) || list(&held["earlier"]).iter().any(is))
        };
        // Each run of the name, oldest first, and whether it goes up.
        let mut runs: Vec<(Option<SystemTime>, bool)> = vec![];
        let mut earlier = vec![];
        for run in list(&record["earlier"]) {
            let up = published(run) || (run["herd"] == herd && !ended(run));
            runs.push((time(&run["created"]), up));
            if up {
                earlier.push(run.clone());
            }
        }
        runs.push((time(&record["created"]), true));
        match earlier.is_empty() {
            true => remove(&mut observed["ledger"][&name], "earlier"),
            false => observed["ledger"][&name]["earlier"] = earlier.into(),
        }
        // Its own machine keeps its mailbox, and numbers the entries by it.
        let elsewhere = record["host"].as_str().is_some_and(|h| Some(h) != here);
        if elsewhere {
            continue;
        }
        // What was written in a run goes where the run does; before the first, nowhere.
        let goes = |at: Option<SystemTime>| {
            let begun = |run: &&(Option<SystemTime>, bool)| run.0 <= at;
            at.is_none() || runs.iter().rfind(begun).is_some_and(|(_, up)| *up)
        };
        let entries = &mut observed["mailboxes"][&name];
        if let Some(entries) = entries.as_array_mut() {
            let sent = list(&folded["mailboxes"][&name]);
            // A log that dropped its oldest entries still numbers the rest from the first (D509).
            let start = crate::herd_state::mailboxes::start(folded, &name);
            let from_the_first = !sent.is_empty()
                && (entries.get(start..)).is_some_and(|rest| rest.starts_with(sent));
            let mut index = 0;
            entries.retain(|entry| {
                index += 1;
                (from_the_first && index <= start)
                    || goes(time(&entry["at"]))
                    || sent.contains(entry)
            });
        }
        if observed["mailboxes"][&name]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            remove(&mut observed["mailboxes"], &name);
        }
        for kind in names(&observed["marks"][&name]) {
            let made = marks.stamp(&name, &kind)?.map(|stamp| stamp.modified);
            if !goes(made) && folded["marks"][&name][&kind].is_null() {
                remove(&mut observed["marks"][&name], &kind);
            }
        }
        if names(&observed["marks"][&name]).is_empty() {
            remove(&mut observed["marks"], &name);
        }
        let written = time(&observed["handoffs"][&name]["written_at"]);
        if written.is_some() && !goes(written) && folded["handoffs"][&name].is_null() {
            remove(&mut observed["handoffs"], &name);
        }
        for store in ["mailboxes", "marks", "handoffs"] {
            if observed[store][&name].is_null() {
                remove(&mut observed[store], &name);
            }
        }
    }
    if let (Share::Since(since), Some(runs)) = (share, observed["gates"].as_array_mut()) {
        let sent = list(&folded["gates"]);
        runs.retain(|run| time(&run["ended"]).is_some_and(|at| at >= since) || sent.contains(run));
    }
    Ok(())
}

fn time(at: &Value) -> Option<SystemTime> {
    humantime::parse_rfc3339(at.as_str()?).ok()
}

fn names(object: &Value) -> Vec<String> {
    let keys = object.as_object().into_iter().flat_map(|o| o.keys());
    keys.cloned().collect()
}

fn list(array: &Value) -> &[Value] {
    array.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn remove(object: &mut Value, key: &str) {
    if let Some(object) = object.as_object_mut() {
        object.remove(key);
    }
}
