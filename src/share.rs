//! The herds this machine shares: those of its own it publishes to the
//! authority it joined, one by one, by `config.toml`'s `[shared]` (D508).

pub mod begun;
pub mod command;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::authority::Herds;
use crate::config::{AuthoritySetting, ServeList, Share};
use crate::herd::FileHerds;
use crate::herd_log::HerdLog;
use crate::host_loop::requests::{self, LastPublishers, Whose, Writer};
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
    /// On a machine that runs `serve`, what says which herds that publishes;
    /// the authority is then its own, and it alone writes there as itself.
    pub serving: Option<Arc<Serving>>,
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

/// Which of this machine's herds its own `serve` publishes: those `[shared]`
/// lists for it, or until `config.toml` has such a list those published
/// already (D508 items 10 and 14, D527).
pub struct Serving {
    config_dir: PathBuf,
    definitions: FileHerds,
    published: Mutex<Published>,
    /// The herds shared as last read, and when `config.toml` was last looked at.
    known: Mutex<Option<(Instant, BTreeSet<String>)>>,
}

/// The herds defined here that `serve` published before it had a list.
enum Published {
    /// Its log hasn't been read yet.
    Unread,
    Are(BTreeSet<String>),
    /// The list is written, so they no longer count.
    Listed,
}

/// Herds a conversion leaves private, each with who else publishes one of its
/// name there, if anyone does.
pub type LeftPrivate = BTreeMap<String, Option<String>>;

/// What [`Serving::convert`] wrote: every herd defined here, by what it is now.
#[derive(Debug, PartialEq)]
pub struct Converted {
    pub shared: BTreeSet<String>,
    pub private: LeftPrivate,
    /// The herds `[shared]` listed for another authority, now off it.
    pub set_aside: Vec<String>,
}

/// All a client is told while this machine can't tell what it shares: the same
/// of every name, and nothing of `config.toml`.
#[derive(Debug)]
pub struct CantTell;

impl std::fmt::Display for CantTell {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("it can't tell yet which herds it shares; `loopherd doctor` there may say why")
    }
}

impl std::error::Error for CantTell {}

impl Serving {
    /// How long what `config.toml` said stands for one more client's read.
    const KNOWN_FOR: Duration = Duration::from_millis(100);

    pub fn new(config_dir: &Path) -> Serving {
        Serving {
            config_dir: config_dir.into(),
            definitions: FileHerds::new(config_dir),
            published: Mutex::new(Published::Unread),
            known: Mutex::default(),
        }
    }

    fn config(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Gives `config.toml` a list for this machine's own `serve` if it has
    /// none: the herds defined here that `log`, its own, holds as published by
    /// it, or no herd once it had a list and left it for another authority.
    /// `None` when it has one. Until this works those herds alone are shared,
    /// and none while the file can't be read.
    pub fn convert(&self, log: &dyn HerdLog) -> Result<Option<Converted>> {
        // First, so that a config repaired later finds them known.
        let (mut shared, mut private) = self.published_to(log)?;
        *self.published.lock().unwrap() = Published::Are(shared.clone());
        let config = self.config();
        match crate::config::serve_list(&config)? {
            ServeList::Has(_) => {
                *self.published.lock().unwrap() = Published::Listed;
                return Ok(None);
            }
            ServeList::Left => {
                let left = std::mem::take(&mut shared).into_iter();
                private.extend(left.map(|herd| (herd, None)));
            }
            ServeList::Never => {}
        }
        let set_aside = crate::config::start_sharing(&config, &shared)?;
        *self.published.lock().unwrap() = Published::Listed;
        Ok(Some(Converted {
            shared,
            private,
            set_aside,
        }))
    }

    /// The herds defined here that `log` holds as published by `serve`, and the others.
    fn published_to(&self, log: &dyn HerdLog) -> Result<(BTreeSet<String>, LeftPrivate)> {
        let listed = log.herds().map_err(|e| anyhow!(e))?;
        let (mut shared, mut private) = (BTreeSet::new(), BTreeMap::new());
        let publishers = LastPublishers::default();
        for herd in self.definitions.names()? {
            let whose = requests::whose(&Writer::Authority, log, &publishers, &listed, &herd);
            match whose.map_err(|e| anyhow!(e))? {
                Whose::Own => drop(shared.insert(herd)),
                Whose::Another(publisher) => drop(private.insert(herd, Some(publisher))),
                Whose::Nobodys => drop(private.insert(herd, None)),
                Whose::CantTell => return Err(requests::cant_tell(&herd)),
            }
        }
        Ok((shared, private))
    }

    /// The herds shared now. Fails, so that nothing is published, while
    /// `config.toml` can't be read or names another authority.
    fn now(&self) -> Result<BTreeMap<String, Share>> {
        let config = self.config();
        let file = crate::config::read(&config)?;
        if let Some(AuthoritySetting::Joined(url) | AuthoritySetting::Hosts(url)) = file.authority {
            bail!(
                "{} names another authority now, {url}; stop `loopherd authority serve`",
                config.display()
            );
        }
        Ok(match crate::config::serve_list(&config)? {
            ServeList::Has(shared) => shared,
            ServeList::Left => BTreeMap::new(),
            ServeList::Never => match &*self.published.lock().unwrap() {
                Published::Unread => bail!("what `serve` published before isn't read yet"),
                Published::Are(herds) => {
                    let herds = herds.iter().cloned();
                    herds.map(|herd| (herd, Share::Whole)).collect()
                }
                Published::Listed => BTreeMap::new(),
            },
        })
    }

    /// Whether `herd` is defined here and not shared, so no client may see it.
    /// While `config.toml` can't be read this goes by what it last said, and
    /// fails, the same for every name, when it never said anything.
    pub fn keeps_private(&self, herd: &str) -> Result<bool> {
        let mut known = self.known.lock().unwrap();
        let fresh = |at: &Instant| at.elapsed() < Serving::KNOWN_FOR;
        if !known.as_ref().is_some_and(|(at, _)| fresh(at)) {
            match (self.now(), &mut *known) {
                (Ok(shares), known) => {
                    *known = Some((Instant::now(), shares.into_keys().collect()))
                }
                (Err(_), Some((at, _))) => *at = Instant::now(),
                (Err(_), None) => return Err(anyhow!(CantTell)),
            }
        }
        let shared = (known.as_ref()).is_some_and(|(_, shared)| shared.contains(herd));
        drop(known);
        Ok(!shared && self.defines(herd)?)
    }

    fn defines(&self, herd: &str) -> Result<bool> {
        Ok(crate::herd::is_name(herd) && self.definitions.present(herd)?)
    }
}

/// Whether the machine configured in `config_dir` runs `serve`, now or at times.
pub fn serves(config_dir: &Path) -> bool {
    match crate::config::read(&config_dir.join("config.toml")).map(|file| file.authority) {
        Ok(Some(AuthoritySetting::Serves(_))) => true,
        Ok(Some(AuthoritySetting::Joined(_) | AuthoritySetting::Hosts(_))) => false,
        _ => crate::serve::has_served(config_dir),
    }
}

/// Whether `herd` is private on a machine that [`serves`], `None` on another
/// and while its `config.toml` has no list for it yet, so that only its log tells.
pub fn kept_private_from_serve(config_dir: &Path, herd: &str) -> Result<Option<bool>> {
    match serves(config_dir) {
        true => unlisted(config_dir, herd),
        false => Ok(None),
    }
}

/// Whether `herd` is defined in `config_dir` and not in the list of its own
/// `serve`, `None` while that never had one.
pub fn unlisted(config_dir: &Path, herd: &str) -> Result<Option<bool>> {
    let shared = match crate::config::serve_list(&config_dir.join("config.toml"))? {
        ServeList::Never => return Ok(None),
        ServeList::Left => BTreeMap::new(),
        ServeList::Has(shared) => shared,
    };
    let defined = crate::herd::is_name(herd) && FileHerds::new(config_dir).present(herd)?;
    Ok(Some(defined && !shared.contains_key(herd)))
}

impl Sharing {
    /// What this machine's own `serve` publishes, by `serving`.
    pub fn served(state: &Path, label: String, serving: Arc<Serving>) -> Sharing {
        Sharing {
            config_dir: serving.config_dir.clone(),
            state: state.into(),
            url: "this machine's own `loopherd authority serve`".into(),
            key: [0; 32],
            device: label,
            hosted: None,
            serving: Some(serving),
        }
    }

    /// Whether `herd` is gone here but may be in the log of this machine's own
    /// `serve`, which then publishes its removal and answers its requests.
    pub fn outlived(&self, herd: &str) -> bool {
        (self.serving.as_ref()).is_some_and(|s| s.defines(herd).is_ok_and(|defined| !defined))
    }

    /// `[shared]` as it is now, or what stands for it on the old form. Fails,
    /// so that nothing is published, while `config.toml` can't be read, names
    /// another authority or has the other form, and once this machine is
    /// paired as another device.
    pub fn now(&self) -> Result<BTreeMap<String, Share>> {
        if let Some(serving) = &self.serving {
            return serving.now();
        }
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
        if self.serving.is_some() {
            let shared = self.now().unwrap_or_default().into_keys().collect();
            return Place::of(&self.state, &self.config_dir, None).hosting(shared);
        }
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
            false if self.outlived(herd) => Ok(()),
            false => bail!("it is no longer listed in [shared]"),
        }
    }

    /// Held by `loopherd host` for each pass, and by a command while it changes
    /// which herds are shared.
    pub fn publishing(&self) -> Result<Lock> {
        hold_publishing(&self.state)
    }

    /// Held by whoever sends `herd`'s state, so that `loopherd host` and a
    /// command never number their events alike, and the host goes on with the
    /// other herds while a command sends this one. Taken before
    /// [`Sharing::publishing`] by one that waits for both.
    pub fn sending(&self, herd: &str) -> Result<Lock> {
        let (file, path) = self.sending_file(herd)?;
        Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }

    /// [`Sharing::sending`], or `None` while another process holds it.
    pub fn try_sending(&self, herd: &str) -> Result<Option<Lock>> {
        let (file, path) = self.sending_file(herd)?;
        Lock::try_take(file).with_context(|| format!("lock {}", path.display()))
    }

    fn sending_file(&self, herd: &str) -> Result<(std::fs::File, PathBuf)> {
        let locks = Path::new("sending").join(format!("{herd}.lock"));
        lock_file(&self.state, &locks)
    }
}

/// What `[shared]` lists on the machine of `paths`, with [`Sharing::publishing`]
/// held so that no command shares another herd meanwhile.
pub fn listed_now(paths: &crate::herd::Paths) -> Result<(Lock, BTreeMap<String, Share>)> {
    let held = hold_publishing(&paths.state)?;
    let shares = crate::config::shares(&paths.config_dir().join("config.toml"))?;
    Ok((held, shares))
}

/// [`Sharing::publishing`] of the machine whose state is in `state`.
fn hold_publishing(state: &Path) -> Result<Lock> {
    let (file, path) = lock_file(state, Path::new("publish.lock"))?;
    Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
}

/// The lock file at `name` in `$STATE/authority`, and its path.
fn lock_file(state: &Path, name: &Path) -> Result<(std::fs::File, PathBuf)> {
    let path = state.join("authority").join(name);
    let dir = path.parent().unwrap_or(state);
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    Ok((file, path))
}

/// `$STATE/authority/host.json`: what the running `loopherd host` shares
/// through, for a command that needs it to. Removed when this drops.
pub struct HostFile(PathBuf);

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct Told {
    pid: u32,
    #[serde(deserialize_with = "crate::serve::kept_url")]
    url: String,
    device: String,
    /// Whether it records each name it grants here, which one before D510 doesn't say.
    #[serde(default)]
    records_grants: bool,
    /// Whether it also hosts the members of followed herds while it shares
    /// some, which one before D526 doesn't.
    #[serde(default)]
    hosts_members: bool,
    /// Whether it leaves a herd that a command sends to that command
    /// ([`Sharing::sending`]), which one before D565 doesn't.
    #[serde(default)]
    leaves_sending: bool,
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
            leaves_sending: true,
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
            && told.leaves_sending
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
                let as_held = |entry: &&Value| {
                    run_at(time(&entry["at"])).is_some_and(|run| run.goes == Goes::AsHeld)
                };
                let as_held = written.iter().filter(as_held).count();
                let goes_up = |entry: &Value| goes_up(time(&entry["at"]));
                let going = match sent.is_empty() {
                    true => entries_after_dropped(written, start, as_held, &goes_up),
                    false => entries_going(written, sent, start, share, &goes_up),
                };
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

/// The mailbox that brings a log that dropped all `start` entries it was sent
/// in step with `written`, `as_held` of whose entries are of runs that went up
/// before and no longer do. The log dropped those first, as they are the
/// oldest, so only what it dropped beyond them is of what `goes_up` now.
/// Entries the log dropped stand as `null`, as only their number counts.
fn entries_after_dropped(
    written: &[Value],
    start: usize,
    as_held: usize,
    goes_up: &dyn Fn(&Value) -> bool,
) -> Vec<Value> {
    let going = written.iter().filter(|entry| goes_up(entry));
    (std::iter::repeat_n(Value::Null, start))
        .chain(going.skip(start.saturating_sub(as_held)).cloned())
        .collect()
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
        from_start.is_some_and(|rest| rest.starts_with(sent))
    };
    if holds(written) {
        let (up, since) = written.split_at(start + sent.len());
        let since = since.iter().filter(|entry| goes_up(entry));
        return up.iter().chain(since).cloned().collect();
    }
    let kept = |entry: &&Value| goes_up(entry) || sent.contains(entry);
    let kept: Vec<Value> = written.iter().filter(kept).cloned().collect();
    // What the log lacks between those it holds, it refused while it took later ones (D565).
    if share == Share::Whole || start == 0 || holds(&kept) {
        return kept;
    }
    // Some of those the log dropped would stay here now, so its own count of
    // them is what holds. It never drops all there was before one it refused.
    let alike = |from: usize| {
        let pairs = kept[from..].iter().zip(sent);
        pairs.take_while(|(a, b)| a == b).count()
    };
    match (0..kept.len()).max_by_key(|&from| alike(from)) {
        Some(from) if alike(from) > 0 && from <= start => (std::iter::repeat_n(Value::Null, start))
            .chain(kept[from..].iter().cloned())
            .collect(),
        _ => kept,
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::herd_log::InProcessLog;

    /// A config dir with herds `alpha` and `beta`, and a log that holds `alpha` as `serve`'s.
    #[test]
    fn a_log_that_dropped_old_entries_is_sent_all_from_the_first_it_lacks_between_others() {
        let all: Vec<Value> = (0..12).map(|n| json!(n)).collect();
        // The first three were left here. Of the nine that went up it refused
        // the seventh, and dropped the first three of those it took.
        let sent: Vec<Value> = [&all[6..9], &all[10..12]].concat();
        let since = Share::Since(SystemTime::UNIX_EPOCH);
        // By now some it dropped would stay here too.
        for left_here in 3..6 {
            let goes_up = |entry: &Value| entry.as_u64().unwrap() >= left_here;
            let going = entries_going(&all, &sent, 3, since, &goes_up);
            let want = [vec![Value::Null; 3], all[6..].to_vec()].concat();
            assert_eq!(going, want, "{left_here}");
        }
    }

    fn desk() -> (tempfile::TempDir, InProcessLog) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("herds")).unwrap();
        for herd in ["alpha", "beta"] {
            let file = dir.path().join(format!("herds/{herd}.toml"));
            std::fs::write(file, "repo = \"/r\"\n").unwrap();
        }
        let log = InProcessLog::new(crate::herd_state::fold);
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        log.append("alpha", "authority:adopt-1", defined).unwrap();
        (dir, log)
    }

    fn text(dir: &tempfile::TempDir) -> String {
        std::fs::read_to_string(dir.path().join("config.toml")).unwrap()
    }

    fn shared(serving: &Serving) -> Vec<String> {
        serving.now().unwrap().into_keys().collect()
    }

    #[test]
    fn a_first_start_shares_what_the_log_holds_and_no_later_one_shares_more() {
        let (dir, log) = desk();
        let wrote = Serving::new(dir.path()).convert(&log).unwrap().unwrap();
        assert_eq!(wrote.shared, ["alpha".to_string()].into());
        assert_eq!(wrote.private, [("beta".to_string(), None)].into());
        assert_eq!(wrote.set_aside, Vec::<String>::new());
        let listed = "shared_on = \"serve\"\n\n[shared]\nalpha = true\n";
        assert_eq!(text(&dir), listed);

        assert!(crate::config::remove_share(&dir.path().join("config.toml"), "alpha").unwrap());
        let serving = Serving::new(dir.path());
        assert_eq!(serving.convert(&log).unwrap(), None);
        assert_eq!(shared(&serving), Vec::<String>::new());
        assert!(serving.keeps_private("alpha").unwrap());
    }

    #[test]
    fn while_the_config_cant_be_read_nothing_is_published_and_no_herd_known_private_shows() {
        let (dir, log) = desk();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "host = \n").unwrap();
        let serving = Serving::new(dir.path());
        assert!(serving.convert(&log).is_err());
        assert!(serving.now().is_err() && serving.keeps_private("beta").is_err());
        let told = |herd| serving.keeps_private(herd).unwrap_err().to_string();
        assert_eq!(told("another"), told("beta"));
        assert_eq!(told("beta"), CantTell.to_string());

        std::fs::write(&config, "").unwrap();
        assert!(serving.convert(&log).unwrap().is_some());
        assert!(!serving.keeps_private("alpha").unwrap());
        std::fs::write(&config, "host = \n").unwrap();
        serving.known.lock().unwrap().as_mut().unwrap().0 -= Serving::KNOWN_FOR;
        assert!(serving.now().is_err());
        assert!(!serving.keeps_private("alpha").unwrap());
        assert!(serving.keeps_private("beta").unwrap());
    }

    #[test]
    fn a_config_repaired_before_the_next_try_hides_no_herd_served_before() {
        let (dir, log) = desk();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "host = \n").unwrap();
        let serving = Serving::new(dir.path());
        assert!(serving.convert(&log).is_err());
        std::fs::write(&config, "host = \"desk\"\n").unwrap();
        assert_eq!(shared(&serving), ["alpha"]);
        assert!(!serving.keeps_private("alpha").unwrap());
    }

    #[test]
    fn a_list_for_another_authority_shares_nothing_and_what_was_served_before_goes_on() {
        let (dir, log) = desk();
        let config = dir.path().join("config.toml");
        let foreign = "[shared]\nbeta = \"2026-12-27T10:00:00Z\"\n";
        std::fs::write(&config, foreign).unwrap();
        let serving = Serving::new(dir.path());
        let wrote = serving.convert(&log).unwrap().unwrap();
        assert_eq!(wrote.shared, ["alpha".to_string()].into());
        assert_eq!(wrote.private, [("beta".to_string(), None)].into());
        assert_eq!(wrote.set_aside, ["beta"]);
        assert_eq!(shared(&serving), ["alpha"]);

        std::fs::write(&config, foreign).unwrap();
        let empty = InProcessLog::new(crate::herd_state::fold);
        let wrote = Serving::new(dir.path()).convert(&empty).unwrap().unwrap();
        assert!(wrote.shared.is_empty());
        assert_eq!(
            wrote.private,
            [("alpha".to_string(), None), ("beta".to_string(), None)].into()
        );
        assert_eq!(wrote.set_aside, ["beta"]);
    }

    #[test]
    fn serve_run_again_after_joining_elsewhere_starts_with_nothing_shared() {
        let (dir, log) = desk();
        let config = dir.path().join("config.toml");
        Serving::new(dir.path()).convert(&log).unwrap();
        let left = crate::config::set_joined_authority(&config, "https://cloud.example").unwrap();
        assert_eq!(left, ["alpha"]);
        crate::config::set_share(&config, "beta", Share::Whole).unwrap();
        let text = std::fs::read_to_string(&config).unwrap();
        let back = text.replace("authority = \"https://cloud.example\"\n", "");
        assert_ne!(back, text);
        std::fs::write(&config, back).unwrap();

        let serving = Serving::new(dir.path());
        assert_eq!(shared(&serving), Vec::<String>::new());
        let wrote = serving.convert(&log).unwrap().unwrap();
        assert!(wrote.shared.is_empty());
        assert_eq!(
            wrote.private,
            [("alpha".to_string(), None), ("beta".to_string(), None)].into()
        );
        assert_eq!(wrote.set_aside, ["beta"]);
        assert_eq!(shared(&serving), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn until_the_table_can_be_written_only_what_was_published_is_shared() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, log) = desk();
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(dir.path(), mode).unwrap();
        };
        mode(0o500);
        let serving = Serving::new(dir.path());
        let failed = serving.convert(&log).is_err();
        let (now, private) = (shared(&serving), serving.keeps_private("beta").unwrap());
        mode(0o700);
        // Root writes it all the same.
        if failed {
            assert_eq!(now, ["alpha"]);
            assert!(private);
            assert!(serving.convert(&log).unwrap().is_some());
        }
        assert_eq!(shared(&serving), ["alpha"]);
    }
}
