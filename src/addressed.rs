//! The requests this machine addresses to another that hosts a member,
//! through the authority it serves or joined (D367).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::authority::{Authority, EmbeddedAuthority, Herds};
use crate::away::{Away, HostedHerd, Unreached, Wait, wait_body};
use crate::broker::{Clearing, ELSEWHERE_WAIT, Elsewhere, Unrecorded};
use crate::config::AuthoritySetting;
use crate::feed::{CheckedBy, Reserve, Reserved};
use crate::grants::{Asks, Grants};
use crate::herd::FileHerds;
use crate::herd_log::{Follow, HerdLog, LogError};
use crate::herd_state;
use crate::host_loop::requests::{self, Done, LastPublishers, Request, Whose, WriteIds};
use crate::serve;
use crate::share::begun::Begun;
use crate::shepherd_inbox::Listening;

pub struct Addressed {
    label: String,
    pairing: Box<dyn Fn() -> Result<serve::Joined> + Send + Sync>,
    /// What to do when the authority can't be reached.
    unreached: &'static str,
    /// The log of the authority this machine serves, if it serves one.
    own_log: Option<PathBuf>,
    /// The config dir of a machine that serves one.
    serves: Option<PathBuf>,
    joined: bool,
    /// This machine's clock, by which `release` judges a reservation's age.
    clock: fn() -> SystemTime,
}

impl Addressed {
    pub fn new(
        label: String,
        pairing: Box<dyn Fn() -> Result<serve::Joined> + Send + Sync>,
        unreached: &'static str,
    ) -> Self {
        Addressed {
            label,
            pairing,
            unreached,
            own_log: None,
            serves: None,
            joined: false,
            clock: SystemTime::now,
        }
    }

    #[cfg(test)]
    pub fn set_clock(&mut self, clock: fn() -> SystemTime) {
        self.clock = clock;
    }

    /// A machine serving its own authority, whose log is in `own_log`, through
    /// the device `serve` pairs for its CLI.
    pub fn serving(config: PathBuf, own_log: PathBuf, label: String) -> Self {
        let log = own_log.clone();
        let serves = Some(config.clone());
        let pairing = Box::new(move || {
            let paired = serve::local(&config)?;
            if !serve::is_served(&log)? {
                bail!("the authority is down; start `loopherd authority serve`");
            }
            Ok(paired)
        });
        let unreached =
            "start `loopherd authority serve`, or restart it to pair this machine's CLI anew";
        Addressed {
            own_log: Some(own_log),
            serves,
            ..Addressed::new(label, pairing, unreached)
        }
    }

    /// A machine paired with a remote authority, through its pairing.
    pub fn paired(config: PathBuf, label: String) -> Self {
        let pairing = Box::new(move || serve::joined(&config));
        Addressed::new(label, pairing, "check the authority is up")
    }

    /// A machine joined to an authority, which hosts no herd of its own.
    pub fn joined(config: PathBuf, label: String) -> Self {
        Addressed {
            joined: true,
            ..Addressed::paired(config, label)
        }
    }

    /// Whether `herd` is one this machine, which serves, keeps private, so that
    /// its `serve` knows nothing of it (D508 item 10).
    fn keeps_private(&self, herd: &str) -> Result<bool> {
        let (Some(config), Some(own_log)) = (&self.serves, &self.own_log) else {
            return Ok(false);
        };
        if let Some(private) = crate::share::unlisted(config, herd)? {
            return Ok(private);
        }
        // Until `serve` has a list, what it published is what it shares.
        let defined = FileHerds::new(config).present(herd)?;
        if !defined || !own_log.exists() {
            return Ok(defined);
        }
        let logged = match serve::JournaledLog::open_unserved(own_log, herd_state::fold)? {
            Some(log) => log.herds().map_err(|e| anyhow!(e))?,
            None => self.read("its herds", |on| on.log.herds())?,
        };
        Ok(!logged.iter().any(|logged| logged == herd))
    }

    /// Reads `what` from the authority's log, failing as [`Unreached`] when
    /// nothing else could be read from it either.
    fn read<T>(
        &self,
        what: &str,
        read: impl FnOnce(&serve::Joined) -> Result<T, LogError>,
    ) -> Result<T> {
        let pairing = (self.pairing)().map_err(|e| Unreached(format!("{e:#}")))?;
        read(&pairing).map_err(|e| {
            let failed = format!("read {what} from {}: {e}", pairing.url);
            // The authority is up: it says itself when to try again.
            if e.turned_away() {
                return Unreached(failed).into();
            }
            let failed = format!("{failed}; {}", self.unreached);
            match e {
                LogError::Transport(_) | LogError::Undecodable(_) => Unreached(failed).into(),
                _ => anyhow!(failed),
            }
        })
    }
}

impl Elsewhere for Addressed {
    fn label(&self) -> &str {
        &self.label
    }

    fn serves(&self) -> bool {
        self.own_log.is_some()
    }

    fn joined(&self) -> bool {
        self.joined
    }

    fn send(&self, herd: &str, host: &str, request: &Request, wait: Duration) -> Result<Done> {
        if self.keeps_private(herd)? {
            bail!("herd {herd} is private to this machine, so {host} can't be reached");
        }
        self.request(herd, Some(host), request, wait)
    }

    fn herd_get(&self, herd: &str, key: &str, warn: &mut dyn FnMut(&str)) -> Result<Done> {
        crate::joined::herd_get(&(self.pairing)()?, herd, key, warn)
    }

    fn away(&self, herd: &str) -> Result<Away> {
        // One that can't be told is asked about, as `serve` itself says whether it has it.
        if self.keeps_private(herd).unwrap_or(false) {
            return Ok(Away::default());
        }
        let snapshot = self.read(herd, |on| on.log.snapshot(herd))?;
        Ok(Away::of(&snapshot.state))
    }

    fn hosted_elsewhere(&self) -> Result<Vec<HostedHerd>> {
        let Some(own_log) = self.own_log.as_ref().filter(|dir| dir.exists()) else {
            return Ok(vec![]);
        };
        let published_by = match self.read("its herds", |on| on.log.listing()) {
            Ok(listing) => listing.published_by,
            Err(_) if stopped_with_only_own_herds(own_log) => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let hosted = published_by.into_iter().map(|(herd, host)| {
            let away = self.away(&herd)?;
            Ok(HostedHerd {
                unreachable_since: away.disconnected_since(&host).map(str::to_string),
                out_of_date: away.out_of_date(&host),
                herd,
                host,
            })
        });
        hosted.collect()
    }

    fn set_waiting(&self, herd: &str, member: &str, wait: Option<&Wait>) -> Result<()> {
        if self.keeps_private(herd)? {
            return Ok(());
        }
        let pairing = (self.pairing)()?;
        let id = WriteIds::new(&pairing.device).next_id();
        if let Err(e) = pairing.log.append(herd, &id, wait_body(member, wait)) {
            bail!("write {herd} to {}: {e}", pairing.url);
        }
        Ok(())
    }

    fn clear_reservations(&self, member: &str) -> Result<Vec<Unrecorded>> {
        if let Some(dir) = &self.own_log {
            if !dir.exists() {
                return Ok(vec![]);
            }
            if let Some(log) = serve::JournaledLog::open_unserved(dir, herd_state::fold)? {
                return clear_in(&log, &self.label, member, (self.clock)());
            }
        }
        let pairing = (self.pairing)()?;
        clear_in(&pairing.log, &pairing.device, member, (self.clock)())
            .with_context(|| format!("clear it in {}; {}", pairing.url, self.unreached))
    }
}

/// How a machine with herds of its own reaches the authority it publishes
/// some to: only for a herd it shares when asked, by `config.toml` as it is
/// then, since a broker runs on while its herd is shared. A private herd
/// reaches none, not even by name (D508).
pub struct OwnHerds {
    config: PathBuf,
    state: PathBuf,
    shared: Addressed,
    hosted: Mutex<Option<Hosted>>,
    asked: Mutex<Asked>,
    /// Why the authority couldn't be asked, and when, so a feed of many names
    /// doesn't wait it out for each.
    down: Mutex<Option<(Instant, String)>>,
    /// The herd last found not to be another machine's, or that couldn't be
    /// told, and when, so a feed with no `loopherd host` asks that once too.
    unmoved: Mutex<Option<(Instant, String)>>,
    /// What this process last saw kept in [`LastTold`], so it's written only on a change.
    told: Mutex<LastTold>,
}

/// What [`OwnHerds::shares_so_far`] asks in the background, and was told.
#[derive(Default)]
struct Asked {
    /// The authority asked, on the old `[authority] url`.
    url: String,
    /// Whether each herd asked about is published from here, as last told.
    herds: BTreeMap<String, bool>,
    about: BTreeSet<String>,
    /// The herds it was asked about and couldn't tell, as last asked.
    untold: BTreeSet<String>,
    asking: bool,
    /// Until when [`OwnHerds::keeps_private`] waits for a first answer.
    patience: Option<Instant>,
}

/// Which herds the authority at `url` last said are published from here, in
/// `$STATE/authority/told-shared.json`, for while it can't say.
#[derive(Default, Serialize, Deserialize)]
struct LastTold {
    #[serde(deserialize_with = "crate::serve::kept_url")]
    url: String,
    herds: BTreeMap<String, bool>,
}

/// What an authority said of the herds a machine still on the old `[authority]
/// url` publishes there, kept briefly, as a watch asks for each herd over and over.
struct Hosted {
    url: String,
    asked: Instant,
    /// The herds it lists, or why that can't be told, and whether it is that
    /// the authority can't be reached.
    listed: Result<Vec<String>, (String, bool)>,
    /// Whose each listed herd asked about is, and its herd file then: with
    /// another file it may be a new herd under a removed one's name.
    whose: BTreeMap<String, (Stamp, Whose)>,
    /// How far each log was read for that, kept for as long as `url` is.
    publishers: LastPublishers,
}

/// When a herd file was last written and its length, `None` without one.
type Stamp = Option<(SystemTime, u64)>;

impl Hosted {
    /// A herd starts being published from here only by a conversion.
    const KEPT: Duration = Duration::from_secs(60);
    const FAILURE_KEPT: Duration = Duration::from_secs(5);

    fn fresh(&self, url: &str) -> bool {
        let kept = match self.listed {
            Ok(_) => Hosted::KEPT,
            Err(_) => Hosted::FAILURE_KEPT,
        };
        self.url == url && self.asked.elapsed() < kept
    }
}

/// How often [`OwnHerds::shares_so_far`]'s thread looks again, mostly at what is kept.
const ASK_AGAIN: Duration = Duration::from_millis(500);

/// How long [`OwnHerds::keeps_private`] waits for an authority's first answer.
const FIRST_ANSWER: Duration = Duration::from_secs(3);

/// How long names are checked here before an authority that was down is asked again.
const DOWN_FOR: Duration = Duration::from_secs(60);

/// Why names are checked here though the authority may well answer.
const NO_HOST: &str = "no `loopherd host` runs here; start it to publish them";

impl OwnHerds {
    pub fn new(config: PathBuf, state: PathBuf, label: String) -> Self {
        let shared = Addressed::paired(config.clone(), label);
        OwnHerds {
            config,
            state,
            shared,
            hosted: Mutex::default(),
            asked: Mutex::default(),
            down: Mutex::default(),
            unmoved: Mutex::default(),
            told: Mutex::default(),
        }
    }

    /// As [`OwnHerds::shares`], without ever waiting for the authority: what
    /// it was found to say so far, and false until then. A thread asks it as
    /// long as this is kept.
    pub fn shares_so_far(self: &Arc<Self>, herd: &str) -> bool {
        let file = crate::config::read(&self.config.join("config.toml"));
        let url = match file.map(|file| file.authority) {
            Ok(Some(AuthoritySetting::Hosts(url))) => url,
            // Told by the file alone.
            _ => return self.shares(herd).unwrap_or(false),
        };
        self.told_so_far(&url, herd).unwrap_or(false)
    }

    /// As [`OwnHerds::shares_so_far`], but of an authority that hasn't said
    /// so far, what it last said.
    pub fn told_shared(self: &Arc<Self>, herd: &str) -> Listening {
        let file = crate::config::read(&self.config.join("config.toml"));
        let told = match file.map(|file| file.authority) {
            Ok(Some(AuthoritySetting::Hosts(url))) => {
                let told = self.told_so_far(&url, herd);
                if told.is_none() {
                    let asking = !self.asked.lock().unwrap().untold.contains(herd);
                    return match self.last_told(&url).get(herd) {
                        Some(true) if asking => Listening::STARTING,
                        // Nothing can be read there now.
                        Some(true) => Listening::YES,
                        None if asking => Listening::UNTOLD,
                        Some(false) | None => Listening::NO,
                    };
                }
                told == Some(true)
            }
            _ => self.shares(herd).unwrap_or(false),
        };
        match told {
            true => Listening::STARTING,
            false => Listening::NO,
        }
    }

    /// Whether the authority at `url` said this process that `herd` is
    /// published from here, `None` until it says. Never waits for it.
    fn told_so_far(self: &Arc<Self>, url: &str, herd: &str) -> Option<bool> {
        let mut asked = self.asked.lock().unwrap();
        if asked.url != url {
            *asked = Asked {
                url: url.into(),
                asking: asked.asking,
                ..Asked::default()
            };
        }
        let known = asked.herds.get(herd).copied();
        asked.about.insert(herd.into());
        if !asked.asking {
            let own = Arc::downgrade(self);
            let ask = move || {
                while let Some(own) = own.upgrade() {
                    own.ask_of_each();
                    drop(own);
                    std::thread::sleep(ASK_AGAIN);
                }
            };
            // One that can't start is tried again at the next ask.
            asked.asking = std::thread::Builder::new().spawn(ask).is_ok();
        }
        known
    }

    /// Finds out about each herd [`OwnHerds::shares_so_far`] was asked about.
    /// One that can't be told now stays as it was.
    fn ask_of_each(&self) {
        let (url, herds) = {
            let asked = self.asked.lock().unwrap();
            let herds: Vec<String> = asked.about.iter().cloned().collect();
            (asked.url.clone(), herds)
        };
        for herd in herds {
            let shared = self.shares(&herd);
            let mut asked = self.asked.lock().unwrap();
            if asked.url != url {
                return;
            }
            match shared {
                Ok(shared) => {
                    asked.untold.remove(&herd);
                    asked.herds.insert(herd, shared);
                }
                Err(_) => drop(asked.untold.insert(herd)),
            }
        }
    }

    /// Whether this machine publishes `herd`. Fails, on the old `[authority]
    /// url`, while its authority can't say.
    pub fn shares(&self, herd: &str) -> Result<bool> {
        let file = crate::config::read(&self.config.join("config.toml"))?;
        match file.authority {
            Some(AuthoritySetting::Hosts(url)) => {
                let shared = match self.whose(&url, herd)? {
                    Whose::CantTell => return Err(requests::cant_tell(herd)),
                    whose => whose == Whose::Own,
                };
                self.keep_told(&url, herd, shared);
                Ok(shared)
            }
            Some(AuthoritySetting::Joined(_)) => Ok(file.shared.contains_key(herd)),
            _ => Ok(false),
        }
    }

    /// Whether `herd` is private on a machine with an authority, where its
    /// keeper counts for nothing (D508). On the old `[authority] url` it is
    /// what the authority says, else what it last said, and `None` when it
    /// never did. Waits for it once, and [`FIRST_ANSWER`] at most.
    pub fn keeps_private(self: &Arc<Self>, herd: &str) -> Option<bool> {
        let file = crate::config::read(&self.config.join("config.toml")).ok();
        let url = match file.as_ref().and_then(|file| file.authority.as_ref()) {
            Some(AuthoritySetting::Hosts(url)) => url.clone(),
            Some(AuthoritySetting::Joined(_)) => {
                return Some(!file?.shared.contains_key(herd));
            }
            _ => {
                let private = crate::share::kept_private_from_serve(&self.config, herd);
                return Some(private.ok().flatten().unwrap_or(false));
            }
        };
        loop {
            let told = self.told_so_far(&url, herd);
            if let Some(shared) = told.or_else(|| self.last_told(&url).get(herd).copied()) {
                return Some(!shared);
            }
            let mut asked = self.asked.lock().unwrap();
            let until = *(asked.patience).get_or_insert_with(|| Instant::now() + FIRST_ANSWER);
            if asked.untold.contains(herd) || Instant::now() >= until {
                return None;
            }
            drop(asked);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn told_file(&self) -> PathBuf {
        self.state.join("authority").join("told-shared.json")
    }

    /// What [`LastTold`] holds for the authority at `url`.
    fn last_told(&self, url: &str) -> BTreeMap<String, bool> {
        let kept = std::fs::read_to_string(self.told_file()).ok();
        let kept: Option<LastTold> = kept.and_then(|text| serde_json::from_str(&text).ok());
        (kept.filter(|kept| kept.url == url)).map_or_else(BTreeMap::new, |kept| kept.herds)
    }

    /// Keeps in [`LastTold`] that the authority at `url` said whether `herd`
    /// is `shared`. One that can't be kept only leaves a later watch untold.
    fn keep_told(&self, url: &str, herd: &str, shared: bool) {
        let mut told = self.told.lock().unwrap();
        if told.url == url && told.herds.get(herd) == Some(&shared) {
            return;
        }
        let mut herds = self.last_told(url);
        let new = herds.insert(herd.into(), shared) != Some(shared);
        *told = LastTold {
            url: url.into(),
            herds,
        };
        if new {
            let file = self.told_file();
            let _ = serde_json::to_string(&*told)
                .map_err(anyhow::Error::from)
                .and_then(|text| crate::joined::write_replacing(&file, &text));
        }
    }

    fn stamp(&self, herd: &str) -> Stamp {
        let stores = EmbeddedAuthority::new(&self.state, Some(&self.config));
        let file = stores.herds().location(herd).ok()?;
        let file = std::fs::metadata(file).ok()?;
        Some((file.modified().ok()?, file.len()))
    }

    /// Whether `loopherd host` began to publish the removal of a herd `herd`
    /// from `url`, so that the one here now is another, private one.
    fn removal_begun(&self, url: &str, herd: &str) -> Result<bool> {
        Ok(Begun::new(&self.state, url).herds()?.contains(herd))
    }

    /// Whose `herd` is on the authority at `url`, on the old `[authority]
    /// url`. Fails when the authority can't say, of this herd or of any.
    fn whose(&self, url: &str, herd: &str) -> Result<Whose> {
        if self.removal_begun(url, herd)? {
            return Ok(Whose::Nobodys);
        }
        let mut kept = self.hosted.lock().unwrap();
        let hosted = match kept.take() {
            Some(fresh) if fresh.fresh(url) => fresh,
            stale => {
                let stale = stale.filter(|stale| stale.url == url);
                let listed = self.shared.read("its herds", |on| on.log.herds());
                Hosted {
                    url: url.into(),
                    // Once it answered: a wait as long as a failure is kept would be waited out again.
                    asked: Instant::now(),
                    listed: listed.map_err(failure),
                    whose: BTreeMap::new(),
                    publishers: stale.map(|stale| stale.publishers).unwrap_or_default(),
                }
            }
        };
        let hosted = kept.insert(hosted);
        let stamp = self.stamp(herd);
        if (hosted.whose.get(herd)).is_some_and(|(asked_with, _)| *asked_with != stamp) {
            hosted.whose.remove(herd);
        }
        if let (Ok(listed), None) = (&hosted.listed, hosted.whose.get(herd)) {
            let publishers = &hosted.publishers;
            let whose = self.shared.read(herd, |on| {
                let device = requests::Writer::Device(on.device.clone());
                requests::whose(&device, &on.log, publishers, listed, herd)
            });
            match whose {
                Ok(whose) => drop(hosted.whose.insert(herd.into(), (stamp, whose))),
                // The next herd's read would fail too, and as slowly.
                Err(e) if e.is::<Unreached>() => {
                    hosted.asked = Instant::now();
                    hosted.listed = Err(failure(e));
                }
                Err(e) => return Err(e),
            }
        }
        match &hosted.listed {
            Ok(_) => match hosted.whose.get(herd) {
                Some((_, whose)) => Ok(whose.clone()),
                None => Ok(Whose::Nobodys),
            },
            Err((why, true)) => Err(Unreached(why.clone()).into()),
            Err((why, false)) => bail!("{why}"),
        }
    }
}

/// `error` in a form that can be given again.
fn failure(error: anyhow::Error) -> (String, bool) {
    (format!("{error:#}"), error.is::<Unreached>())
}

impl Elsewhere for OwnHerds {
    fn label(&self) -> &str {
        self.shared.label()
    }

    fn serves(&self) -> bool {
        false
    }

    fn send(&self, herd: &str, host: &str, request: &Request, wait: Duration) -> Result<Done> {
        match self.shares(herd)? {
            true => self.shared.send(herd, host, request, wait),
            false => bail!("herd {herd} is private to this machine, so {host} can't be reached"),
        }
    }

    fn away(&self, herd: &str) -> Result<Away> {
        match self.shares(herd)? {
            true => self.shared.away(herd),
            false => Ok(Away::default()),
        }
    }

    fn set_waiting(&self, herd: &str, member: &str, wait: Option<&Wait>) -> Result<()> {
        match self.shares(herd)? {
            true => self.shared.set_waiting(herd, member, wait),
            false => Ok(()),
        }
    }

    /// Asked for by name alone, which only a machine that shares a herd sends.
    fn clear_reservations(&self, member: &str) -> Result<Vec<Unrecorded>> {
        match crate::config::publishing_authority(&self.config.join("config.toml"))? {
            Some(url) => {
                let mut found = self.shared.clear_reservations(member)?;
                let left = (found.iter())
                    .filter(|r| r.clearing != Clearing::Cleared)
                    .map(|r| r.herd.as_str());
                let left: BTreeSet<&str> = left.collect();
                let kept = Grants::new(&self.state, &url);
                // One its herd's log no longer has, too, as of a herd renamed since.
                for (herd, host) in kept.forget(member, &left, (self.shared.clock)())? {
                    if !found.iter().any(|r| r.herd == herd) {
                        found.push(Unrecorded {
                            host,
                            clearing: Clearing::Cleared,
                            herd,
                        });
                    }
                }
                Ok(found)
            }
            None => Ok(vec![]),
        }
    }
}

impl Reserve for OwnHerds {
    /// Through the authority, so that `loopherd host` grants the name. While
    /// either is down, this machine checks its own records: no other grants
    /// names in the herds it publishes (D508 item 16). It stops unless they
    /// hold every name granted in `herd` (D510 item 1).
    fn reserve(&self, herd: &str, member: &str, card: &str) -> Result<(Reserved, CheckedBy)> {
        self.reserve_or_here(herd, member, card, None)
    }

    fn reserve_unasked(
        &self,
        herd: &str,
        member: &str,
        card: &str,
        why: &str,
    ) -> Result<(Reserved, CheckedBy)> {
        self.reserve_or_here(herd, member, card, Some(why))
    }
}

impl OwnHerds {
    /// As [`Reserve::reserve`], but not through the authority when `unasked`
    /// says why it couldn't be. Who publishes the herd is still asked, which
    /// waits for no `loopherd host`.
    fn reserve_or_here(
        &self,
        herd: &str,
        member: &str,
        card: &str,
        unasked: Option<&str>,
    ) -> Result<(Reserved, CheckedBy)> {
        let file = crate::config::read(&self.config.join("config.toml"))
            .context("feed can't tell where to reserve names")?;
        let (url, old_form) = match file.authority {
            Some(AuthoritySetting::Hosts(url)) => (url, true),
            Some(AuthoritySetting::Joined(url)) if file.shared.contains_key(herd) => (url, false),
            // Nobody else starts its members.
            _ => return Ok((Reserved::Granted, CheckedBy::Authority)),
        };
        let grants = Grants::new(&self.state, &url);
        let host_runs = crate::host_loop::host_running(&self.state)?;
        let mut untold = None;
        if old_form {
            // Known here, so whether the authority answers is no matter.
            if self.removal_begun(&url, herd)? {
                return Ok((Reserved::Granted, CheckedBy::Authority));
            }
            if self.known_down(true).is_none() {
                match self.is_private(&url, herd, &grants)? {
                    Ok(true) => return Ok((Reserved::Granted, CheckedBy::Authority)),
                    Ok(false) => {}
                    Err(why) => untold = Some(why),
                }
            }
        } else if !host_runs {
            self.refuse_moved(herd, &grants)?;
        }
        // One started since can be asked.
        let unasked = unasked.filter(|why| *why != NO_HOST).map(str::to_string);
        let why = unasked.or(untold);
        let why = match why.or_else(|| self.known_down(host_runs)) {
            Some(why) => why,
            None => match self.through_authority(herd, member, card)? {
                Ok(reserved) => return Ok((reserved, CheckedBy::Authority)),
                Err(why) => {
                    *self.down.lock().unwrap() = Some((Instant::now(), why.clone()));
                    why
                }
            },
        };
        if host_runs && !crate::share::records_grants(&self.state) {
            bail!(
                "names can't be checked on this machine, as the `loopherd host` that runs here \
                 is an older one, which keeps no record of those it grants; restart it, and feed \
                 again once it has reached the authority"
            );
        }
        let stores = EmbeddedAuthority::new(&self.state, Some(&self.config));
        let asks = Asks::ThisFeed(self.shared.label());
        let taken = grants.take(stores.ledger(), herd, member, card, asks, SystemTime::now())?;
        let reserved = taken.map_or_else(Reserved::HeldBy, |_| Reserved::Granted);
        Ok((reserved, CheckedBy::Here(why)))
    }

    /// Why asking the authority is no use now, if that is known already.
    fn known_down(&self, host_runs: bool) -> Option<String> {
        if !host_runs {
            return Some(NO_HOST.into());
        }
        let down = self.down.lock().unwrap();
        let lately = down.as_ref().filter(|(at, _)| at.elapsed() < DOWN_FOR);
        lately.map(|(_, why)| why.clone())
    }

    /// Whether `herd` is private on the old `[authority] url`, whose file
    /// doesn't say: only the authority tells. While it can't, this is false
    /// and only a full record lets a feed go on (D510 item 7). Fails for a
    /// herd published from here that another machine publishes now. The inner
    /// error is why it can't be told of `herd` alone: the authority isn't down.
    fn is_private(&self, url: &str, herd: &str, grants: &Grants) -> Result<Result<bool, String>> {
        match self.whose(url, herd) {
            Ok(Whose::Own) => Ok(Ok(false)),
            Ok(Whose::Another(device)) if grants.has(herd)? => {
                grants.doubt(herd)?;
                Err(moved(&device, herd))
            }
            Ok(Whose::Another(_) | Whose::Nobodys) => Ok(Ok(true)),
            Ok(Whose::CantTell) => Ok(Err(unasked(&requests::cant_tell(herd)))),
            Err(e) => {
                *self.down.lock().unwrap() = Some((Instant::now(), unasked(&e)));
                Ok(Ok(false))
            }
        }
    }

    /// Fails when the authority says another machine publishes `herd` now,
    /// which no `loopherd host` was here to see. One that can't be asked says nothing.
    fn refuse_moved(&self, herd: &str, grants: &Grants) -> Result<()> {
        let mut unmoved = self.unmoved.lock().unwrap();
        if (unmoved.as_ref()).is_some_and(|(at, known)| known == herd && at.elapsed() < DOWN_FOR) {
            return Ok(());
        }
        if let Ok(pairing) = (self.shared.pairing)()
            && let Ok(listing) = pairing.log.listing()
            && let Some(device) = listing.published_by.get(herd)
            && *device != pairing.device
        {
            grants.doubt(herd)?;
            return Err(moved(device, herd));
        }
        *unmoved = Some((Instant::now(), herd.into()));
        Ok(())
    }

    /// `loopherd host`'s answer, or why none came. Fails when it refuses for
    /// another reason than a holder.
    fn through_authority(
        &self,
        herd: &str,
        member: &str,
        card: &str,
    ) -> Result<Result<Reserved, String>> {
        match self.shares(herd) {
            Ok(true) => {}
            Ok(false) => return Ok(Ok(Reserved::Granted)),
            Err(e) => {
                // An unreadable `config.toml` says nothing of who else may start the member.
                crate::config::read(&self.config.join("config.toml"))
                    .context("feed can't tell where to reserve names")?;
                return Ok(Err(unasked(&e)));
            }
        }
        match self.shared.send_reserve(herd, member, card) {
            Err(e) => Ok(Err(unasked(&e))),
            Ok(done) if done.unreached => Ok(Err(unasked(&anyhow!(done.message)))),
            Ok(done) => reserved_as(member, &done).map(Ok),
        }
    }
}

fn unasked(error: &anyhow::Error) -> String {
    format!("the authority couldn't be asked: {error:#}")
}

fn moved(device: &str, herd: &str) -> anyhow::Error {
    anyhow!("{device} publishes {herd} now, so its names are granted there, not here")
}

/// Whether no `serve` runs on the log in `dir`, and no other device
/// publishes a herd there. False when the log can't be read to tell.
fn stopped_with_only_own_herds(dir: &Path) -> bool {
    let Ok(Some(log)) = serve::JournaledLog::open_unserved(dir, herd_state::fold) else {
        return false;
    };
    let publishers = LastPublishers::default();
    log.herds().is_ok_and(|herds| {
        herds
            .iter()
            .all(|herd| matches!(publishers.device(&log, herd), Ok(None)))
    })
}

/// Ends each herd's reservation of `member` in `log` that is no longer live,
/// writing as `label`. Its age is judged by the earlier of `now`, this
/// machine's clock, and the authority's, so neither running fast ends one
/// just made, and one dated ahead of that is left. So is one the authority
/// refuses to clear, as an authority that doesn't send its clock may (D476).
fn clear_in(
    log: &dyn HerdLog,
    label: &str,
    member: &str,
    now: SystemTime,
) -> Result<Vec<Unrecorded>> {
    let mut ids = WriteIds::new(label);
    let mut found = vec![];
    let listing = log.listing().map_err(|e| anyhow!(e))?;
    let now = listing.now.map_or(now, |authority| authority.min(now));
    for herd in listing.herds {
        let state = log.snapshot(&herd).map_err(|e| anyhow!(e))?.state;
        let Some(reserved) = herd_state::reservation(&state, member, now) else {
            continue;
        };
        let mut clearing = match (reserved.live, reserved.dated_ahead) {
            (true, _) => Clearing::Live,
            (false, true) => Clearing::DatedAhead(reserved.at.into()),
            (false, false) => Clearing::Cleared,
        };
        if clearing == Clearing::Cleared {
            let cleared = herd_state::reservation_cleared(&state, member);
            match log.append(&herd, &ids.next_id(), cleared) {
                Ok(_) => {}
                Err(e) if e.forbidden() => clearing = Clearing::StillLive,
                Err(e) => return Err(anyhow!(e)),
            }
        }
        found.push(Unrecorded {
            host: reserved.host.into(),
            clearing,
            herd,
        });
    }
    Ok(found)
}

impl Reserve for Addressed {
    /// Sent to no host, so the herd's host's runner arbitrates it. On that
    /// host itself, while no `serve` holds the log, reserved in the log here.
    /// Nobody else starts a private herd's members, so it reserves nothing.
    fn reserve(&self, herd: &str, member: &str, card: &str) -> Result<(Reserved, CheckedBy)> {
        if self.keeps_private(herd)? {
            return Ok((Reserved::Granted, CheckedBy::Authority));
        }
        if let Some(dir) = &self.own_log
            && let Some(log) = serve::JournaledLog::open_unserved(dir, herd_state::fold)?
        {
            let reserved = self.reserve_in(&log, herd, member, card)?;
            return Ok((reserved, CheckedBy::OwnLog));
        }
        let reserved = reserved_as(member, &self.send_reserve(herd, member, card)?)?;
        Ok((reserved, CheckedBy::Authority))
    }
}

impl Addressed {
    /// Logs the reservation, so a `serve` started before the member's record
    /// lands grants the name to no other device.
    fn reserve_in(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        member: &str,
        card: &str,
    ) -> Result<Reserved> {
        let now = SystemTime::now();
        if let Some(host) = held_by_another(log, member, &self.label, now)? {
            return Ok(Reserved::HeldBy(host));
        }
        let at = humantime::format_rfc3339_seconds(now).to_string();
        let body = json!({"kind": "reservation", "member": member, "card": card, "host": self.label, "at": at});
        log.append(herd, &WriteIds::new(&self.label).next_id(), body)
            .map_err(|e| anyhow!(e))?;
        Ok(Reserved::Granted)
    }

    fn send_reserve(&self, herd: &str, member: &str, card: &str) -> Result<Done> {
        let request = Request::Reserve {
            member: member.into(),
            card: card.into(),
        };
        self.request(herd, None, &request, ELSEWHERE_WAIT)
    }
}

/// What `done` answers to a request to reserve `member`.
fn reserved_as(member: &str, done: &Done) -> Result<Reserved> {
    if done.code == 0 {
        return Ok(Reserved::Granted);
    }
    match requests::holder_named(member, &done.message) {
        Some(host) => Ok(Reserved::HeldBy(host)),
        None => bail!("{}", done.message),
    }
}

impl Addressed {
    fn request(
        &self,
        herd: &str,
        to: Option<&str>,
        request: &Request,
        wait: Duration,
    ) -> Result<Done> {
        let pairing = (self.pairing)()?;
        // One quick try, as a write the authority may not have taken is retried for seconds.
        if let Err(e) = pairing.log.herds() {
            bail!("reach {}: {e}; {}", pairing.url, self.unreached);
        }
        // A joined machine reads a record naming no host as on its authority's
        // address, which isn't the label `serve` answers to; it runs what names no host.
        let to = to.filter(|to| !self.joined || *to != crate::joined::url_host(&pairing.url));
        let log = &pairing.log;
        let follow =
            |herd: &str, cursor: u64| Box::new(log.follow(herd, cursor)) as Box<dyn Follow>;
        let id = WriteIds::new(&pairing.device).next_id();
        requests::send(log, &follow, herd, &id, request, to, wait)
    }
}

/// The machine other than `here` that `log` says holds `member`'s name at
/// `now`: in any herd, its unreleased record's host, else its reservation's,
/// however old.
fn held_by_another(
    log: &dyn HerdLog,
    member: &str,
    here: &str,
    now: SystemTime,
) -> Result<Option<String>> {
    let another = |host: &&str| *host != here;
    for herd in log.herds().map_err(|e| anyhow!(e))? {
        let state = log.snapshot(&herd).map_err(|e| anyhow!(e))?.state;
        let record = &state["ledger"][member];
        let recorded = record["released_at"]
            .is_null()
            .then(|| record["host"].as_str())
            .flatten()
            .filter(another);
        let reserved =
            herd_state::reservation(&state, member, now).filter(|reserved| another(&reserved.host));
        let holder = recorded.map(str::to_string);
        if let Some(holder) = holder.or(reserved.map(|r| r.holder())) {
            return Ok(Some(holder));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;
    use crate::herd_log::{Appended, Event, InProcessLog, Snapshot};
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::{Ledger, MemLedger};

    #[test]
    fn only_a_herd_unshared_on_a_joined_machine_is_known_private() {
        let dir = TempDir::new().unwrap();
        let own = OwnHerds::new(dir.path().into(), dir.path().into(), "laptop".into());
        let own = Arc::new(own);
        let config = dir.path().join("config.toml");
        let joined = "authority = \"https://192.0.2.1:7443\"\n[shared]\nzeta = true\n";
        std::fs::write(&config, joined).unwrap();
        assert_eq!(own.keeps_private("mine"), Some(true));
        assert_eq!(own.keeps_private("zeta"), Some(false));
        std::fs::write(&config, "").unwrap();
        assert_eq!(own.keeps_private("mine"), Some(false));
    }

    /// A desk that serves its own authority, with nothing running `serve`,
    /// unless [`Desk::paired_to_remote`] made it.
    struct Desk {
        dir: TempDir,
        desk: Addressed,
    }

    impl Desk {
        fn new() -> Desk {
            Desk::paired_at("https://192.0.2.1:7443")
        }

        fn paired_at(url: &str) -> Desk {
            let dir = pairing_in("local.json", url);
            let log = serve::log_dir(dir.path());
            let desk = Addressed::serving(dir.path().into(), log, "desk".into());
            Desk { dir, desk }
        }

        /// A desk paired with the remote authority at `url`, with no log of its own.
        fn paired_to_remote(url: &str) -> Desk {
            let dir = pairing_in("client.json", url);
            let desk = Addressed::paired(dir.path().into(), "desk".into());
            Desk { dir, desk }
        }

        /// The log as a starting `serve` opens it, held until dropped.
        fn log(&self) -> serve::JournaledLog {
            serve::JournaledLog::open(&serve::log_dir(self.dir.path()), herd_state::fold).unwrap()
        }

        fn logged(self, events: &[(&str, Value)]) -> Desk {
            let log = self.log();
            for (n, (herd, body)) in events.iter().enumerate() {
                log.append(herd, &format!("w{n}"), body.clone()).unwrap();
            }
            drop(log);
            self
        }

        fn reserve(&self) -> Result<(Reserved, CheckedBy)> {
            self.desk.reserve("alpha", "pr-7", "7")
        }
    }

    /// A config dir whose `authority/<file>` pairs desk with the authority at `url`.
    fn pairing_in(file: &str, url: &str) -> TempDir {
        let dir = TempDir::new().unwrap();
        let authority = dir.path().join("authority");
        std::fs::create_dir(&authority).unwrap();
        let pairing = json!({"url": url, "device": "desk", "token": "t", "pin": "00".repeat(32)});
        std::fs::write(authority.join(file), pairing.to_string()).unwrap();
        dir
    }

    /// The URL of an authority that hangs up on every connection, and how many it has had.
    fn hangs_up() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = tcp.unwrap().read(&mut [0; 1]);
            }
        });
        (url, connections)
    }

    fn reserved_by(host: &str, age: Duration) -> Value {
        let at = humantime::format_rfc3339_seconds(SystemTime::now() - age).to_string();
        json!({"kind": "reservation", "member": "pr-7", "card": "7", "host": host, "at": at})
    }

    fn recorded(host: &str, retired: bool) -> Value {
        let record = json!({"name": "pr-7", "host": host, "retired": retired});
        json!({"kind": "ledger.member_set", "member": "pr-7", "record": record})
    }

    fn released(host: &str) -> Value {
        let mut event = recorded(host, true);
        event["record"]["released_at"] = json!("2026-12-19T10:00:00Z");
        event
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn on_the_old_form_only_a_listed_herd_published_from_here_is_shared() {
        let config = TempDir::new().unwrap();
        let people = crate::test_fakes::cloud_people();
        let held = Arc::new(crate::herd_log::InProcessLog::new(crate::herd_state::fold));
        let mut remote = crate::test_fakes::RemoteAuthority::hosting_log(
            config.path(),
            people,
            "p-dana",
            held.clone(),
        );
        let log = serve::joined(config.path()).unwrap().log;
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        log.append("alpha", "desk-adopt-1", defined).unwrap();
        // Named there by a request alone, as an authority from before D557 left it.
        held.append(
            "asked",
            "desk:1",
            json!({"kind": "request", "verb": "pause"}),
        )
        .unwrap();
        let own = OwnHerds::new(config.path().into(), config.path().into(), "desk".into());

        for _ in 0..2 {
            assert!(own.shares("alpha").unwrap());
            assert!(!own.shares("asked").unwrap());
            assert!(!own.shares("beta").unwrap());
            // Kept for the next times.
            remote.stop();
        }
    }

    #[test]
    fn on_the_old_form_a_herd_made_under_a_removed_ones_name_is_asked_about_anew() {
        let config = TempDir::new().unwrap();
        let people = crate::test_fakes::cloud_people();
        let _remote = crate::test_fakes::RemoteAuthority::hosting(config.path(), people, "p-dana");
        let log = serve::joined(config.path()).unwrap().log;
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        log.append("alpha", "desk-adopt-1", defined).unwrap();
        let herds = config.path().join("herds");
        std::fs::create_dir_all(&herds).unwrap();
        let file = herds.join("alpha.toml");
        std::fs::write(&file, "repo = \"/r\"\n").unwrap();
        let own = OwnHerds::new(config.path().into(), config.path().into(), "desk".into());
        assert!(own.shares("alpha").unwrap());

        std::fs::remove_file(&file).unwrap();
        log.append("alpha", "desk-sync-2", json!({"kind": "herd.removed"}))
            .unwrap();
        std::fs::write(&file, "repo = \"/secret-client\"\n").unwrap();

        assert!(!own.shares("alpha").unwrap());
    }

    #[test]
    fn on_the_old_form_what_is_shared_so_far_never_waits_for_an_authority_that_hangs() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let config = pairing_in("client.json", &url);
        let old_form = format!("[authority]\nurl = \"{url}\"\n");
        std::fs::write(config.path().join("config.toml"), old_form).unwrap();
        let own = Arc::new(OwnHerds::new(
            config.path().into(),
            config.path().into(),
            "desk".into(),
        ));

        let start = Instant::now();
        assert!(!own.shares_so_far("alpha"));
        assert_eq!(own.told_shared("alpha"), Listening::UNTOLD);
        // Asked meanwhile, and never answered.
        let _asking = listener.accept().unwrap();
        assert!(!own.shares_so_far("alpha") && !own.shares_so_far("beta"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn on_the_old_form_a_herd_is_kept_private_by_what_the_authority_last_said() {
        let config = TempDir::new().unwrap();
        let people = crate::test_fakes::cloud_people();
        let mut remote =
            crate::test_fakes::RemoteAuthority::hosting(config.path(), people, "p-dana");
        let log = serve::joined(config.path()).unwrap().log;
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        log.append("alpha", "desk-adopt-1", defined).unwrap();
        let fresh = || {
            let (config, state) = (config.path().into(), config.path().into());
            Arc::new(OwnHerds::new(config, state, "desk".into()))
        };
        let own = fresh();
        assert!(own.shares("alpha").unwrap() && !own.shares("mine").unwrap());
        remote.stop();
        // Before this process was told anything.
        assert_eq!(fresh().told_shared("mine"), Listening::NO);
        assert!(fresh().told_shared("alpha").shared);

        let own = fresh();

        assert_eq!(own.keeps_private("mine"), Some(true));
        assert_eq!(own.keeps_private("alpha"), Some(false));
        assert_eq!(own.keeps_private("new"), None);
        // Asked of all three by now, and told of none.
        let told = ["alpha", "mine", "new"].map(|herd| own.told_shared(herd));
        assert_eq!(told, [Listening::YES, Listening::NO, Listening::NO]);
    }

    #[test]
    fn on_the_old_form_keepers_wait_once_and_briefly_for_an_authority_that_hangs() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let config = pairing_in("client.json", &url);
        let old_form = format!("[authority]\nurl = \"{url}\"\n");
        std::fs::write(config.path().join("config.toml"), old_form).unwrap();
        let (dir, state) = (config.path().into(), config.path().into());
        let own = Arc::new(OwnHerds::new(dir, state, "desk".into()));

        let start = Instant::now();
        for herd in ["alpha", "beta", "gamma", "alpha"] {
            assert_eq!(own.keeps_private(herd), None);
        }
        assert!(start.elapsed() < 2 * FIRST_ANSWER, "{:?}", start.elapsed());
    }

    #[test]
    fn on_the_old_form_what_is_shared_so_far_becomes_what_the_authority_says() {
        let config = TempDir::new().unwrap();
        let people = crate::test_fakes::cloud_people();
        let _remote = crate::test_fakes::RemoteAuthority::hosting(config.path(), people, "p-dana");
        let log = serve::joined(config.path()).unwrap().log;
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        log.append("alpha", "desk-adopt-1", defined).unwrap();
        let own = Arc::new(OwnHerds::new(
            config.path().into(),
            config.path().into(),
            "desk".into(),
        ));

        let start = Instant::now();
        while !own.shares_so_far("alpha") {
            assert!(start.elapsed() < Duration::from_secs(20), "never told");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!own.shares_so_far("beta"));
        assert_eq!(own.told_shared("alpha"), Listening::STARTING);
    }

    #[test]
    fn on_the_old_form_an_authority_that_cant_say_is_an_error_asked_for_once_for_every_herd() {
        let (url, connections) = hangs_up();
        let config = pairing_in("client.json", &url);
        let old_form = format!("[authority]\nurl = \"{url}\"\n");
        std::fs::write(config.path().join("config.toml"), old_form).unwrap();
        let own = OwnHerds::new(config.path().into(), config.path().into(), "desk".into());

        let error = own.shares("alpha").unwrap_err();
        let tried = connections.load(Ordering::SeqCst);
        let again = own.shares("beta").unwrap_err();

        assert!(
            error.is::<Unreached>() && again.is::<Unreached>(),
            "{again:#}"
        );
        assert!(!format!("{again:#}").contains("beta"), "{again:#}");
        assert!(tried > 0);
        assert_eq!(connections.load(Ordering::SeqCst), tried);
    }

    #[test]
    fn what_the_authority_said_under_another_spelling_of_it_is_still_known() {
        let dir = TempDir::new().unwrap();
        let own = OwnHerds::new(dir.path().into(), dir.path().into(), "laptop".into());
        std::fs::create_dir_all(dir.path().join("authority")).unwrap();
        let kept = json!({"url": "https://Cloud.Example:443", "herds": {"alpha": true}});
        std::fs::write(own.told_file(), kept.to_string()).unwrap();

        let told = own.last_told("https://cloud.example:443");

        assert_eq!(told, BTreeMap::from([("alpha".into(), true)]));
    }

    #[test]
    fn a_herd_another_device_took_over_while_no_host_ran_here_isnt_fed_even_once_it_cant_be_asked()
    {
        let dir = TempDir::new().unwrap();
        let people = crate::test_fakes::cloud_people();
        let mut remote = crate::test_fakes::RemoteAuthority::hosting(dir.path(), people, "p-dana");
        let pairing = serve::joined(dir.path()).unwrap();
        let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        let published = pairing.log.append("alpha", "desk-adopt-1", defined);
        published.unwrap();
        let authority = dir.path().join("authority");
        let kept = json!({"url": pairing.url, "herds": {"alpha": {}}});
        std::fs::write(authority.join("grants.json"), kept.to_string()).unwrap();
        let reserve = |member| {
            let own = OwnHerds::new(dir.path().into(), dir.path().into(), "laptop".into());
            own.reserve("alpha", member, "7")
        };

        let (ours, by) = reserve("pr-7").unwrap();
        // This machine is another device now, so the publisher is a stranger to it.
        let client = authority.join("client.json");
        let mut paired: Value =
            serde_json::from_str(&std::fs::read_to_string(&client).unwrap()).unwrap();
        paired["device"] = "laptop".into();
        std::fs::write(&client, paired.to_string()).unwrap();
        let moved = reserve("pr-8").unwrap_err().to_string();
        remote.stop();
        let down = reserve("pr-8").unwrap_err().to_string();

        assert_eq!(ours, Reserved::Granted);
        assert!(matches!(by, CheckedBy::Here(_)), "{by:?}");
        assert!(moved.starts_with("desk publishes alpha now"), "{moved}");
        assert!(down.contains("no full record"), "{down}");
    }

    /// `loopherd host` running on the state dir `dir`, as long as this is kept.
    fn host_running_in(dir: &Path, url: &str) -> impl Sized {
        let lock = crate::host_loop::take_host_lock(dir).unwrap();
        let told = crate::share::HostFile::write(&crate::share::Sharing {
            config_dir: dir.into(),
            state: dir.into(),
            url: url.into(),
            key: [0; 32],
            device: "desk".into(),
            hosted: None,
            serving: None,
        });
        (lock, told.unwrap())
    }

    #[test]
    fn a_name_reserved_unasked_is_checked_here_without_a_word_to_the_authority() {
        let (url, connections) = hangs_up();
        let dir = pairing_in("client.json", &url);
        let config = format!("authority = \"{url}\"\n[shared]\nalpha = true\n");
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let kept = json!({"url": url, "herds": {"alpha": {}}});
        std::fs::write(dir.path().join("authority/grants.json"), kept.to_string()).unwrap();
        let _host = host_running_in(dir.path(), &url);
        let own = OwnHerds::new(dir.path().into(), dir.path().into(), "desk".into());

        let why = "the host hasn't answered";
        let answer = own.reserve_unasked("alpha", "pr-7", "7", why).unwrap();

        assert_eq!(answer, (Reserved::Granted, CheckedBy::Here(why.into())));
        assert_eq!(connections.load(Ordering::SeqCst), 0);
        own.reserve_unasked("alpha", "pr-8", "8", NO_HOST).unwrap();
        let asked = connections.load(Ordering::SeqCst);
        assert!(asked > 0, "a host started since is asked");
    }

    #[test]
    fn on_the_old_form_a_name_reserved_unasked_stops_a_feed_whose_herd_another_device_took_over() {
        for (host_runs, why) in [(false, NO_HOST), (true, "the host hasn't answered")] {
            let dir = TempDir::new().unwrap();
            let people = crate::test_fakes::cloud_people();
            let _remote = crate::test_fakes::RemoteAuthority::hosting(dir.path(), people, "p-dana");
            let pairing = serve::joined(dir.path()).unwrap();
            let defined = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
            (pairing.log.append("alpha", "desk-adopt-1", defined)).unwrap();
            let authority = dir.path().join("authority");
            let kept = json!({"url": pairing.url, "herds": {"alpha": {}}});
            std::fs::write(authority.join("grants.json"), kept.to_string()).unwrap();
            let _host = host_runs.then(|| host_running_in(dir.path(), &pairing.url));
            let reserve = |member| {
                let own = OwnHerds::new(dir.path().into(), dir.path().into(), "laptop".into());
                own.reserve_unasked("alpha", member, "7", why)
            };

            let ours = reserve("pr-7").unwrap();
            // This machine is another device now, so the publisher is a stranger to it.
            let client = authority.join("client.json");
            let mut paired: Value =
                serde_json::from_str(&std::fs::read_to_string(&client).unwrap()).unwrap();
            paired["device"] = "laptop".into();
            std::fs::write(&client, paired.to_string()).unwrap();
            let moved = reserve("pr-8").unwrap_err().to_string();

            assert_eq!(ours, (Reserved::Granted, CheckedBy::Here(why.into())));
            let events = pairing.log.read_after("alpha", 0).unwrap();
            assert_eq!(events.len(), 1, "no request was sent: {events:?}");
            assert!(moved.starts_with("desk publishes alpha now"), "{moved}");
        }
    }

    #[test]
    fn a_private_herds_feed_reserves_nothing_and_a_shared_ones_does() {
        let desk = Desk::new();
        let config = desk.dir.path().join("config.toml");
        std::fs::create_dir_all(desk.dir.path().join("herds")).unwrap();
        std::fs::write(desk.dir.path().join("herds/alpha.toml"), "repo = \"/r\"\n").unwrap();
        let logged = || desk.log().herds().unwrap();

        std::fs::write(&config, "shared_on = \"serve\"\n[shared]\nbeta = true\n").unwrap();
        assert_eq!(desk.reserve().unwrap().0, Reserved::Granted);
        assert!(desk.desk.away("alpha").is_ok());
        desk.desk.set_waiting("alpha", "pr-7", None).unwrap();
        assert_eq!(logged(), Vec::<String>::new());

        std::fs::write(&config, "shared_on = \"serve\"\n[shared]\nalpha = true\n").unwrap();
        assert_eq!(desk.reserve().unwrap().0, Reserved::Granted);
        assert_eq!(logged(), ["alpha"]);
    }

    #[test]
    fn a_name_nobody_holds_is_granted_here_and_a_serve_started_after_finds_it_reserved() {
        let desk = Desk::new();
        let started = Instant::now();

        let answer = desk.reserve().unwrap();

        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(answer, (Reserved::Granted, CheckedBy::OwnLog));
        let state = desk.log().snapshot("alpha").unwrap().state;
        let reserved = herd_state::reservation(&state, "pr-7", SystemTime::now()).unwrap();
        assert_eq!((reserved.host, reserved.live), ("desk", true));
        assert_eq!(state["reservations"]["pr-7"]["card"], "7");
    }

    #[test]
    fn a_name_another_machine_holds_in_the_log_is_refused_naming_it() {
        for held in [
            ("alpha", reserved_by("laptop", 29 * MINUTE)),
            ("alpha", recorded("laptop", false)),
            ("beta", recorded("laptop", false)),
            ("beta", reserved_by("laptop", 29 * MINUTE)),
            ("alpha", recorded("laptop", true)),
        ] {
            let desk = Desk::new().logged(std::slice::from_ref(&held));

            let answer = desk.reserve().unwrap();

            let refused = (Reserved::HeldBy("laptop".into()), CheckedBy::OwnLog);
            assert_eq!(answer, refused, "{held:?}");
        }
    }

    #[test]
    fn another_machines_reservation_with_no_member_recorded_holds_its_name_past_30_minutes() {
        for age in [31 * MINUTE, 48 * 60 * MINUTE] {
            let desk = Desk::new().logged(&[("alpha", reserved_by("laptop", age))]);

            let (reserved, checked_by) = desk.reserve().unwrap();

            assert_eq!(checked_by, CheckedBy::OwnLog);
            let Reserved::HeldBy(holder) = reserved else {
                panic!("granted a name the laptop reserved {age:?} ago");
            };
            assert!(holder.starts_with("laptop since "), "{holder}");
            assert!(holder.contains("`loopherd release pr-7`"), "{holder}");
        }
    }

    #[test]
    fn clearing_an_old_reservation_frees_its_name_and_a_live_one_stays() {
        for (age, clearing) in [
            (31 * MINUTE, Clearing::Cleared),
            (29 * MINUTE, Clearing::Live),
        ] {
            let desk = Desk::new().logged(&[("alpha", reserved_by("laptop", age))]);

            let found = desk.desk.clear_reservations("pr-7").unwrap();

            let expected = Unrecorded {
                herd: "alpha".into(),
                host: "laptop".into(),
                clearing: clearing.clone(),
            };
            assert_eq!(found, [expected]);
            let granted = desk.reserve().unwrap().0 == Reserved::Granted;
            assert_eq!(granted, clearing == Clearing::Cleared, "{age:?}");
        }
    }

    #[test]
    fn a_machine_whose_clock_is_40_minutes_slow_leaves_a_reservation_just_made() {
        let mut desk = Desk::new().logged(&[("alpha", reserved_by("laptop", Duration::ZERO))]);
        desk.desk.set_clock(|| SystemTime::now() - 40 * MINUTE);

        let found = desk.desk.clear_reservations("pr-7").unwrap();

        assert!(
            matches!(found[0].clearing, Clearing::DatedAhead(_)),
            "{found:?}"
        );
        assert_eq!(desk.reserve().unwrap().0, Reserved::HeldBy("laptop".into()));
    }

    /// An authority's log as an operator's device reaches it, which refuses
    /// what `serve` does but doesn't send its clock, as one from before D483.
    struct ByOperator(InProcessLog);

    impl HerdLog for ByOperator {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            mut body: Value,
        ) -> Result<Appended, LogError> {
            let operator = serve::Holder {
                person: Some("p-1".into()),
                device: "laptop".into(),
                role: serve::Role::Operator,
                phone: false,
            };
            operator
                .stamp(&mut body)
                .map_err(|why| LogError::Transport(format!("forbidden: {why}")))?;
            self.0.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.0.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
            self.0.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.0.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.0.compact(herd, through)
        }
    }

    #[test]
    fn a_clear_the_authority_refuses_leaves_that_reservation_and_clears_the_later_ones() {
        let log = InProcessLog::new(herd_state::fold);
        for (herd, age) in [("alpha", 25 * MINUTE), ("beta", 31 * MINUTE)] {
            log.append(herd, "w-1", reserved_by("desk", age)).unwrap();
        }
        let authority = ByOperator(log);
        let fast = SystemTime::now() + 10 * MINUTE;

        let found = clear_in(&authority, "laptop", "pr-7", fast).unwrap();

        let clearings: Vec<_> = found
            .iter()
            .map(|r| (r.herd.as_str(), r.clearing.clone()))
            .collect();
        assert_eq!(
            clearings,
            [("alpha", Clearing::StillLive), ("beta", Clearing::Cleared)]
        );
        let reserved = |herd| authority.snapshot(herd).unwrap().state["reservations"].clone();
        assert_eq!(reserved("alpha")["pr-7"]["host"], "desk");
        assert_eq!(reserved("beta"), json!({}));
    }

    #[test]
    fn a_machine_that_never_served_has_no_reservation_to_clear_and_gets_no_log() {
        let desk = Desk::new();

        let found = desk.desk.clear_reservations("pr-7").unwrap();

        assert_eq!(found, []);
        assert!(!serve::log_dir(desk.dir.path()).exists());
    }

    #[test]
    fn a_released_record_and_this_machines_own_hold_nothing() {
        for free in [
            reserved_by("desk", 31 * MINUTE),
            reserved_by("desk", MINUTE),
            released("laptop"),
            recorded("desk", false),
        ] {
            let desk = Desk::new().logged(&[("alpha", free.clone())]);

            let answer = desk.reserve().unwrap();

            assert_eq!(answer, (Reserved::Granted, CheckedBy::OwnLog), "{free}");
        }
    }

    #[test]
    fn a_serve_that_runs_but_never_answers_still_fails_the_reserve() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hangs_up = format!("https://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                let _ = tcp.unwrap().read(&mut [0; 1]);
            }
        });
        let desk = Desk::paired_at(&hangs_up);
        let serving = desk.log();

        let error = desk.reserve().unwrap_err().to_string();

        assert!(error.starts_with("reach https://127.0.0.1:"), "{error}");
        assert!(serving.herds().unwrap().is_empty());
    }

    /// Runs `ask` while a reserve on this machine holds the log for half a second.
    fn during_a_slow_reserve<T: Send>(desk: &Desk, ask: impl FnOnce() -> T + Send) -> T {
        let dir = serve::log_dir(desk.dir.path());
        let reserving = serve::JournaledLog::open_unserved(&dir, herd_state::fold)
            .unwrap()
            .unwrap();
        std::thread::scope(|scope| {
            let asked = scope.spawn(ask);
            std::thread::sleep(Duration::from_millis(500));
            drop(reserving);
            asked.join().unwrap()
        })
    }

    #[test]
    fn a_reserve_waits_out_another_on_this_machine_and_never_takes_it_for_serve() {
        let desk = Desk::new();
        let started = Instant::now();

        let answer = during_a_slow_reserve(&desk, || desk.reserve().unwrap());

        assert_eq!(answer, (Reserved::Granted, CheckedBy::OwnLog));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_log_another_feed_holds_too_long_errs_saying_so_and_that_running_again_retries() {
        let desk = Desk::new();
        let dir = serve::log_dir(desk.dir.path());
        let _reserving = serve::JournaledLog::open_unserved(&dir, herd_state::fold)
            .unwrap()
            .unwrap();

        let errors = std::thread::scope(|scope| {
            let feed = scope.spawn(|| desk.reserve().unwrap_err());
            let doctor = scope.spawn(|| serve::is_served(&dir).unwrap_err());
            [feed.join().unwrap(), doctor.join().unwrap()]
        });

        for error in errors {
            let said = format!("{error:#}");
            assert!(
                said.starts_with(
                    "another loopherd on this machine, such as a feed, is still reading the \
                     authority's log; nothing changed, and the next feed or doctor retries"
                ),
                "{said}"
            );
        }
    }

    #[test]
    fn a_request_during_a_reserve_on_this_machine_still_finds_serve_down() {
        let desk = Desk::new();
        let started = Instant::now();

        let error = during_a_slow_reserve(&desk, || desk.desk.away("alpha").unwrap_err());

        assert_eq!(
            error.to_string(),
            "the authority is down; start `loopherd authority serve`"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn reserves_racing_on_one_machine_while_serve_is_down_are_all_granted_here() {
        let desk = Desk::new();
        let names: Vec<String> = (1..=8).map(|n| format!("pr-{n}")).collect();

        std::thread::scope(|scope| {
            for name in &names {
                let reserve = || desk.desk.reserve("alpha", name, "7").unwrap();
                scope.spawn(move || {
                    assert_eq!(reserve(), (Reserved::Granted, CheckedBy::OwnLog));
                });
            }
        });

        let state = desk.log().snapshot("alpha").unwrap().state;
        assert_eq!(state["reservations"].as_object().unwrap().len(), 8);
    }

    #[test]
    fn a_request_for_another_host_fails_at_once_while_serve_is_down() {
        let desk = Desk::paired_at("https://192.0.2.1:7443");
        let started = Instant::now();

        let error = desk.desk.away("alpha").unwrap_err().to_string();

        assert_eq!(
            error,
            "the authority is down; start `loopherd authority serve`"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// `status`'s stderr on `desk`, whose ledger has a member on laptop in each of `herds`.
    fn status_warnings(desk: &Desk, herds: &[&str]) -> String {
        let mut ledger = MemLedger::default();
        for herd in herds {
            let member = serde_json::from_value(json!({
                "name": format!("{herd}-1"), "pane_id": "w1:p2", "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
                "created": "2026-12-01T00:00:00Z", "herd": herd, "host": "laptop",
            }));
            ledger.record(member.unwrap()).unwrap();
        }
        let out = crate::status::status(
            &FakeHerdr::new(&[]),
            &ledger,
            &crate::pause::Pauses::under(desk.dir.path()),
            None,
            crate::herd_view::Options::default(),
            crate::status::Format::Text { color: false },
            None,
            &crate::watch::WatchLocks::in_dir(desk.dir.path()),
            &crate::away::read(Some(&desk.desk), &ledger, None),
            None,
        );
        out.unwrap().stderr
    }

    fn assert_warned_once_of_hosts(warned: &str) {
        let starts = "warning: read which hosts are connected: ";
        assert!(warned.starts_with(starts), "{warned}");
        assert_eq!(warned.lines().count(), 1, "{warned}");
    }

    #[test]
    fn status_warns_once_that_host_states_are_unread_while_serve_is_down() {
        let desk = Desk::new().logged(&[("alpha", recorded("laptop", false))]);

        let warned = status_warnings(&desk, &["alpha", "beta"]);

        assert_eq!(
            warned,
            "warning: read which hosts are connected: the authority is down; \
             start `loopherd authority serve`\n"
        );
    }

    #[test]
    fn status_tries_an_authority_that_does_not_answer_once_however_many_herds_it_reads() {
        let (url, connections) = hangs_up();
        let desk = Desk::paired_at(&url);
        let _serving = desk.log();

        let warned = status_warnings(&desk, &["alpha", "beta", "gamma"]);

        assert_warned_once_of_hosts(&warned);
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn status_tries_a_remote_authority_that_does_not_answer_once_however_many_herds_it_reads() {
        let (url, connections) = hangs_up();
        let desk = Desk::paired_to_remote(&url);

        let warned = status_warnings(&desk, &["alpha", "beta", "gamma"]);

        assert_warned_once_of_hosts(&warned);
        assert!(
            warned.contains(&format!("read alpha from {url}")),
            "{warned}"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn status_after_serve_was_stopped_for_good_warns_of_nothing() {
        let own = json!({"kind": "paused.cleared"});
        let desk = Desk::new().logged(&[("alpha", own), ("beta", recorded("desk", false))]);

        assert_eq!(status_warnings(&desk, &[]), "");
    }

    #[test]
    fn status_while_serve_is_down_warns_when_another_device_publishes_a_herd_here() {
        let desk = Desk::new();
        let log = desk.log();
        let body = json!({"kind": "paused.cleared"});
        log.append("alpha", "laptop-sync-1", body).unwrap();
        drop(log);

        let warned = status_warnings(&desk, &[]);

        assert!(warned.contains("the authority is down"), "{warned}");
        assert_eq!(warned.lines().count(), 1, "{warned}");
    }

    #[test]
    fn status_on_a_machine_that_never_served_warns_of_nothing() {
        assert_eq!(status_warnings(&Desk::new(), &[]), "");
    }
}
