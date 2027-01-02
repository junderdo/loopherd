//! The herds this machine shares: those of its own it publishes to the
//! authority it joined, one by one, by `config.toml`'s `[shared]` (D508).

pub mod command;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::config::{AuthoritySetting, Share};
use crate::joined::Place;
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
    /// While `config.toml` has the old `[authority] url`, what stands for the
    /// list it lacks.
    pub hosted: Option<Arc<Hosting>>,
}

/// A `config.toml` with the old `[authority] url`, and the herds published
/// from here already: they alone are shared, whole, until it is converted
/// (D508 item 14).
pub struct Hosting {
    config: PathBuf,
    url: String,
    published: Mutex<BTreeSet<String>>,
    /// The file's text while it neither hosts nor joins, and since when.
    neither: Mutex<Option<(String, Instant)>>,
}

impl Hosting {
    /// How long a file that names no authority holds still before it counts as
    /// written so, not as caught while someone rewrites it.
    const HELD_STILL: Duration = Duration::from_secs(2);

    pub fn new(config: PathBuf, url: String, published: BTreeSet<String>) -> Hosting {
        Hosting {
            config,
            url,
            published: Mutex::new(published),
            neither: Mutex::default(),
        }
    }

    pub fn published(&self) -> BTreeSet<String> {
        self.published.lock().unwrap().clone()
    }

    pub fn publish_only(&self, published: BTreeSet<String>) {
        *self.published.lock().unwrap() = published;
    }

    /// Takes off `herd`, whose removal is about to be published or already is,
    /// so that one made under its name is private.
    pub fn forget(&self, herd: &str) {
        self.published.lock().unwrap().remove(herd);
    }

    /// Whether the file has another form for good: it joins an authority, or
    /// has held still without hosting on this one. Asked again and again.
    pub fn over(&self) -> bool {
        let mut neither = self.neither.lock().unwrap();
        let text = std::fs::read_to_string(&self.config).unwrap_or_default();
        match crate::config::read(&self.config).map(|file| file.authority) {
            Ok(Some(AuthoritySetting::Joined(_))) => return true,
            Ok(Some(AuthoritySetting::Hosts(url))) if url == self.url => *neither = None,
            Err(_) => *neither = None,
            Ok(_) => match &*neither {
                Some((seen, since)) if *seen == text => {
                    return since.elapsed() >= Hosting::HELD_STILL;
                }
                _ => *neither = Some((text, Instant::now())),
            },
        }
        false
    }
}

impl Sharing {
    /// `[shared]` as it is now, or what stands for it on the old form. Fails,
    /// so that nothing is published, while `config.toml` can't be read, names
    /// another authority or has the other form, and once this machine is
    /// paired as another device.
    pub fn now(&self) -> Result<BTreeMap<String, Share>> {
        let config = self.config_dir.join("config.toml");
        let file = crate::config::read(&config)?;
        let shares = match (file.authority, &self.hosted) {
            (Some(AuthoritySetting::Joined(url)), None) if url == self.url => file.shared,
            (Some(AuthoritySetting::Hosts(url)), Some(hosting)) if url == self.url => {
                let published = hosting.published().into_iter();
                published.map(|herd| (herd, Share::Whole)).collect()
            }
            (_, Some(_)) => bail!("{} no longer hosts on {}", config.display(), self.url),
            (_, None) => bail!(
                "{} no longer joins {}; restart `loopherd host`",
                config.display(),
                self.url
            ),
        };
        if let Some(device) = crate::serve::paired_device(&self.config_dir)
            && device != self.device
        {
            bail!(
                "this machine is paired as {device} now, not {}; restart `loopherd host`",
                self.device
            );
        }
        Ok(shares)
    }

    /// Whether what this was read from is gone, by [`Hosting::over`].
    pub fn over(&self) -> bool {
        self.hosted.as_ref().is_some_and(|hosting| hosting.over())
    }

    /// This machine's place on that authority, every herd here private but these.
    pub fn place(&self) -> Place {
        let place = Place::of(&self.state, &self.config_dir, Some(&self.key));
        match &self.hosted {
            Some(hosting) => place.hosting(hosting.published()),
            None => place,
        }
    }

    /// Fails unless `herd` is shared now, read again so that a herd taken off
    /// the list, or a `config.toml` that can't be read, stops the next write.
    pub fn check(&self, herd: &str) -> Result<()> {
        match self.now()?.contains_key(herd) {
            true => Ok(()),
            false => bail!("it is no longer listed in [shared]"),
        }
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
    /// Whether it records each name it grants here, which one before D510 doesn't say.
    #[serde(default)]
    records_grants: bool,
    /// Whether it also hosts the members of followed herds while it shares
    /// some, which one before D526 doesn't.
    #[serde(default)]
    hosts_members: bool,
}

impl HostFile {
    pub fn write(sharing: &Sharing) -> Result<HostFile> {
        let path = host_file(&sharing.state);
        let told = Told {
            pid: std::process::id(),
            url: sharing.url.clone(),
            device: sharing.device.clone(),
            records_grants: true,
            hosts_members: true,
        };
        crate::joined::write_replacing(&path, &serde_json::to_string(&told)?)?;
        Ok(HostFile(path))
    }

    /// Says what the same host shares through now, with no moment in between
    /// when it says nothing.
    pub fn rewrite(self, sharing: &Sharing) -> Result<HostFile> {
        let written = HostFile::write(sharing)?;
        // Dropped, it would remove what was just written.
        std::mem::forget(self);
        Ok(written)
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

/// What the `loopherd host` running for `state` says it shares through, if it does.
fn told(state: &Path) -> Option<Told> {
    let holder = crate::lock::live_holder(&crate::host_loop::host_lock_path(state));
    let text = std::fs::read_to_string(host_file(state)).ok()?;
    let told: Told = serde_json::from_str(&text).ok()?;
    holder.is_none_or(|pid| pid == told.pid).then_some(told)
}

/// Whether the `loopherd host` running for `state` records each name it grants there.
pub fn records_grants(state: &Path) -> bool {
    told(state).is_some_and(|told| told.records_grants)
}

/// The `loopherd host` running here, as `doctor` sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Running {
    No,
    /// One that, while it publishes shared herds, leaves followed ones' members alone.
    OneJob,
    Yes,
}

pub fn running(state: &Path) -> Result<Running> {
    Ok(match crate::host_loop::host_running(state)? {
        false => Running::No,
        true if told(state).is_some_and(|told| told.hosts_members) => Running::Yes,
        true => Running::OneJob,
    })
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
    let shares = told(&sharing.state).is_some_and(|told| {
        told.url == sharing.url
            && told.device == sharing.device
            && told.records_grants
            && told.hosts_members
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

/// What of a herd's own [`cut`] kept on this machine.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Left {
    /// Runs of its members.
    pub runs: usize,
    /// Mailbox entries written in its runs.
    pub entries: usize,
}

/// Where a run goes when its herd is shared.
#[derive(Clone, Copy, PartialEq)]
enum Goes {
    /// As it is here.
    Up,
    /// Nowhere: it ended before the share, or was another herd's.
    Nowhere,
    /// As its log holds it: it went up before, and ended before this share.
    AsHeld,
}

/// Takes out of `observed`, `herd`'s stores in the fold's shape, what stays
/// on this machine: with a time, what had ended before `share`; always, what
/// other herds left under a name `herd` uses since, in its earlier runs,
/// mailbox, marks and handoff. Each run of a name is told apart, as a herd
/// may have been private between two of them. What `folded`, its log's state,
/// holds already stays, so nothing published is ever taken back.
pub fn cut(
    observed: &mut Value,
    folded: &Value,
    herd: &str,
    share: Share,
    here: Option<&str>,
    marks: &dyn Marks,
) -> Result<Left> {
    let mut left = Left::default();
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
        let goes = |run: &Value| match (held_run(held, run).is_some(), ended(run)) {
            (true, true) => Goes::AsHeld,
            (false, true) => Goes::Nowhere,
            (false, false) if run["herd"] != herd => Goes::Nowhere,
            (_, false) => Goes::Up,
        };
        // Each run of the name, oldest first.
        let runs: Vec<Run> = (list(&record["earlier"]).iter())
            .chain([&record])
            .map(|run| Run {
                begun: time(&run["created"]),
                goes: goes(run),
                own: run["herd"] == herd,
            })
            .collect();
        left.runs += (runs.iter())
            .filter(|run| run.own && run.goes == Goes::Nowhere)
            .count();
        let newest = runs.last().map_or(Goes::Nowhere, |run| run.goes);
        observed["ledger"][&name] = match newest {
            Goes::Up => {
                let mut up = record.clone();
                let earlier: Vec<Value> = (list(&record["earlier"]).iter().zip(&runs))
                    .filter_map(|(run, Run { goes, .. })| match goes {
                        Goes::Up => Some(run.clone()),
                        Goes::Nowhere => None,
                        Goes::AsHeld => held_run(held, run).map(|held| retired_as(held, run)),
                    })
                    .collect();
                match earlier.is_empty() {
                    true => remove(&mut up, "earlier"),
                    false => up["earlier"] = earlier.into(),
                }
                up
            }
            // Whichever of its runs the log holds last, which may be an earlier one here.
            Goes::Nowhere | Goes::AsHeld => {
                let same = |run: &&Value| run["created"] == held["created"];
                let ours = list(&record["earlier"]).iter().chain([&record]).find(same);
                ours.map_or(held.clone(), |run| retired_as(held.clone(), run))
            }
        };
        // What was written in a run goes where the run does; before the first, nowhere.
        let run_at = |at: Option<SystemTime>| match at {
            None => runs.last(),
            at => runs.iter().rfind(|run| run.begun <= at),
        };
        let goes_up = |at| run_at(at).is_some_and(|run| run.goes == Goes::Up);
        let elsewhere = record["host"].as_str().is_some_and(|h| Some(h) != here);
        match elsewhere {
            // Its own machine keeps its mailbox, and numbers the entries by it.
            true if newest == Goes::Up => continue,
            true => remove(&mut observed["mailboxes"], &name),
            false => {
                let written = list(&observed["mailboxes"][&name]);
                let sent = list(&folded["mailboxes"][&name]);
                // A log that dropped its oldest entries still numbers the rest from the first (D509).
                let start = crate::herd_state::mailboxes::start(folded, &name);
                let goes_up = |entry: &Value| goes_up(time(&entry["at"]));
                let going = entries_going(written, sent, start, share, &goes_up);
                let others = |entry: &&Value| {
                    run_at(time(&entry["at"])).is_none_or(|run| !run.own)
                        && !goes_up(entry)
                        && !sent.contains(entry)
                };
                let others = written.iter().filter(others).count();
                left.entries += written.len().saturating_sub(going.len() + others);
                observed["mailboxes"][&name] = going.into();
            }
        }
        let held_marks = &folded["marks"][&name];
        if newest != Goes::Up {
            observed["marks"][&name] = held_marks.clone();
            observed["handoffs"][&name] = folded["handoffs"][&name].clone();
        }
        for kind in names(&observed["marks"][&name]) {
            let made = marks.stamp(&name, &kind)?.map(|stamp| stamp.modified);
            if newest != Goes::Up || goes_up(made) {
                continue;
            }
            match held_marks[&kind].is_null() {
                true => remove(&mut observed["marks"][&name], &kind),
                false => observed["marks"][&name][&kind] = held_marks[&kind].clone(),
            }
        }
        let written = time(&observed["handoffs"][&name]["written_at"]);
        if written.is_some() && !goes_up(written) {
            observed["handoffs"][&name] = folded["handoffs"][&name].clone();
        }
        for store in ["ledger", "mailboxes", "marks", "handoffs"] {
            let empty = match &observed[store][&name] {
                Value::Array(list) => list.is_empty(),
                Value::Object(object) => object.is_empty(),
                other => other.is_null(),
            };
            if empty {
                remove(&mut observed[store], &name);
            }
        }
    }
    if let (Share::Since(since), Some(runs)) = (share, observed["gates"].as_array_mut()) {
        let sent = list(&folded["gates"]);
        runs.retain(|run| time(&run["ended"]).is_some_and(|at| at >= since) || sent.contains(run));
    }
    Ok(left)
}

/// One run of a member's name, as [`cut`] sorts them.
struct Run {
    begun: Option<SystemTime>,
    goes: Goes,
    /// Whether it was the shared herd's.
    own: bool,
}

/// `run` as `held`, its name's record in the herd's log, holds it.
fn held_run(held: &Value, run: &Value) -> Option<Value> {
    if held.is_null() {
        return None;
    }
    let mut newest = held.clone();
    remove(&mut newest, "earlier");
    let mut runs = list(&held["earlier"]).iter().chain([&newest]);
    (runs.find(|other| other["created"] == run["created"])).cloned()
}

/// `held`, a run as its herd's log holds it, with how `run`, the same one
/// here, ended since.
fn retired_as(mut held: Value, run: &Value) -> Value {
    if held["retired"] != true && run["retired"] == true {
        for key in ["retired", "retired_at", "outcome"] {
            if !run[key].is_null() {
                held[key] = run[key].clone();
            }
        }
    }
    held
}

/// The mailbox that brings a log holding `sent`, its entries from `start` on,
/// in step with `written`: what `goes_up`, and what the log holds already.
/// Entries the log dropped may stand as `null`, as only their number counts.
fn entries_going(
    written: &[Value],
    sent: &[Value],
    start: usize,
    share: Share,
    goes_up: &dyn Fn(&Value) -> bool,
) -> Vec<Value> {
    let holds = |entries: &[Value]| {
        let from_start = entries.get(start..);
        !sent.is_empty() && from_start.is_some_and(|rest| rest.starts_with(sent))
    };
    if holds(written) {
        let (up, since) = written.split_at(start + sent.len());
        let since = since.iter().filter(|entry| goes_up(entry));
        return up.iter().chain(since).cloned().collect();
    }
    let kept = |entry: &&Value| goes_up(entry) || sent.contains(entry);
    let kept: Vec<Value> = written.iter().filter(kept).cloned().collect();
    if sent.is_empty() || share == Share::Whole || holds(&kept) {
        return kept;
    }
    // What stayed here lies between the entries the log holds, and some of
    // those it dropped would stay here now, so the log's own count is what holds.
    let mut rest = written.iter();
    match sent.iter().all(|entry| rest.any(|other| other == entry)) {
        true => (std::iter::repeat_n(Value::Null, start))
            .chain(sent.iter().cloned())
            .chain(rest.filter(|entry| goes_up(entry)).cloned())
            .collect(),
        false => kept,
    }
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
