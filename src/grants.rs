//! The names granted in the herds this machine publishes, kept here so its
//! own feed can check them while the authority or `loopherd host` is down
//! (D508 item 16, D510). Only this machine grants names in those herds:
//! `loopherd host` to the machines that ask, and this feed to itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::herd_log::{Event, HerdLog, LogError};
use crate::herd_state::{self, Reservation};
use crate::host_loop::requests::{Writer, may_yet_land};
use crate::ledger::{AgentRecord, Ledger};
use crate::lock::Lock;

/// `$STATE/authority/grants.json`, for the herds published to `url`.
pub struct Grants {
    path: PathBuf,
    url: String,
}

/// A name granted in a herd, in the shape the herd's fold keeps a reservation.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Grant {
    card: Value,
    host: String,
    at: String,
    /// This machine's feed took it by itself. It is kept until its member
    /// starts or it is cleared, even once its herd's log no longer holds it: an
    /// earlier run's record landing there ends it (D510 item 5).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    taken: bool,
    /// One taken, which its herd's log wasn't sent yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unpublished: bool,
}

/// Each herd's grants by member. A herd's are its log's reservations as last
/// read, and what was granted since. One with no entry was never read.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Kept {
    #[serde(deserialize_with = "crate::serve::kept_url")]
    url: String,
    herds: BTreeMap<String, BTreeMap<String, Grant>>,
    /// Herds whose entry may lack names granted there, until `loopherd host`
    /// reads their log again. What it does hold still holds its names.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unsure: BTreeSet<String>,
}

/// Who asks for a name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Asks<'a> {
    /// The device named, through `loopherd host`, which logs the grant itself.
    Device(&'a str),
    /// This machine's own feed, under its label, without asking the authority.
    ThisFeed(&'a str),
}

impl Grants {
    pub fn new(state: &Path, url: &str) -> Self {
        Grants {
            path: state.join("authority").join("grants.json"),
            url: url.into(),
        }
    }

    /// `None` on a machine that publishes no herd to a remote authority.
    pub fn of(paths: &crate::herd::Paths) -> Result<Option<Self>> {
        let config = paths.config_dir().join("config.toml");
        let url = crate::config::publishing_authority(&config)?;
        Ok(url.map(|url| Grants::new(&paths.state, &url)))
    }

    /// Records `member` of `herd` as granted for the task `card`, on disk
    /// before it returns, and gives the grant's time; else who holds the name:
    /// another machine, by a grant in any herd or an unreleased record. Fails
    /// for this feed when the names granted in `herd` aren't all known here.
    pub fn take(
        &self,
        ledger: &dyn Ledger,
        herd: &str,
        member: &str,
        card: &str,
        asks: Asks,
        now: SystemTime,
    ) -> Result<Result<String, String>> {
        let (host, taken) = match asks {
            Asks::Device(device) => (device, false),
            Asks::ThisFeed(label) => (label, true),
        };
        let _held = self.lock()?;
        let mut kept = self.read()?;
        if taken && !kept.knows(herd) {
            bail!(
                "names can't be checked on this machine, which has no full record of those \
                 granted in {herd}; start `loopherd host` if none runs, and feed again once it \
                 has reached the authority"
            );
        }
        let entries = ledger.entries().context("ledger")?;
        let recorded = (entries.get(member))
            .filter(|record| record.released_at.is_none())
            .and_then(|record| record.host.as_deref().or(ledger.host()))
            .filter(|holder| *holder != host);
        if let Some(holder) = recorded {
            return Ok(Err(holder.into()));
        }
        let another = |granted: &Reservation| granted.host != host;
        let here = ledger.host();
        if let Some(holder) = kept.holder(member, entries.get(member), here, now, &another) {
            return Ok(Err(holder));
        }
        let at = humantime::format_rfc3339_seconds(now).to_string();
        let grant = Grant {
            card: card.into(),
            host: host.into(),
            at: at.clone(),
            taken,
            unpublished: taken,
        };
        if !kept.herds.contains_key(herd) {
            kept.unsure.insert(herd.into());
        }
        let names = kept.herds.entry(herd.into()).or_default();
        names.insert(member.into(), grant);
        self.write(&kept)?;
        Ok(Ok(at))
    }

    /// Who holds `member` by a grant, in any herd, that `holds` at `now`.
    pub fn holder(
        &self,
        ledger: &dyn Ledger,
        member: &str,
        now: SystemTime,
        holds: &dyn Fn(&Reservation) -> bool,
    ) -> Result<Option<String>> {
        let kept = self.read()?;
        let entries = ledger.entries().context("ledger")?;
        Ok(kept.holder(member, entries.get(member), ledger.host(), now, holds))
    }

    /// Forgets the grants of `member` that `release` may end at `now`, in
    /// every herd but `left`, and gives the herd and host of each.
    pub fn forget(
        &self,
        member: &str,
        left: &BTreeSet<&str>,
        now: SystemTime,
    ) -> Result<Vec<(String, String)>> {
        let _held = self.lock()?;
        let mut kept = self.read()?;
        let mut forgotten = vec![];
        for (herd, names) in &mut kept.herds {
            let ends = |grant: &Grant| {
                let granted = grant.reservation(member, now);
                !granted.live && !granted.dated_ahead
            };
            if !left.contains(herd.as_str()) && names.get(member).is_some_and(ends) {
                let grant = names.remove(member).expect("found above");
                forgotten.push((herd.clone(), grant.host));
            }
        }
        if !forgotten.is_empty() {
            self.write(&kept)?;
        }
        Ok(forgotten)
    }

    /// Whether `herd` needs [`Grants::settle`] though its log is unchanged:
    /// this machine's feed took a name its log wasn't sent yet, or the names
    /// granted there aren't all known here.
    pub fn unsettled(&self, herd: &str) -> Result<bool> {
        let kept = self.read()?;
        let names = kept.herds.get(herd);
        let unpublished = names.is_some_and(|names| names.values().any(|grant| grant.unpublished));
        Ok(unpublished || !kept.knows(herd))
    }

    /// Stops this feed taking names in `herd` by itself until the next
    /// [`Grants::settle`], as another machine may grant them.
    pub fn doubt(&self, herd: &str) -> Result<()> {
        if !self.read()?.knows(herd) {
            return Ok(());
        }
        let _held = self.lock()?;
        let mut kept = self.read()?;
        kept.unsure.insert(herd.into());
        self.write(&kept)
    }

    /// Whether anything is kept of `herd`, as once this machine published it.
    pub fn has(&self, herd: &str) -> Result<bool> {
        Ok(self.read()?.herds.contains_key(herd))
    }

    /// Drops what is kept of `herd`, which nobody publishes, so that no name
    /// of a private herd's holds or is told to another machine.
    pub fn leave_out(&self, herd: &str) -> Result<()> {
        if !self.has(herd)? {
            return Ok(());
        }
        let _held = self.lock()?;
        let mut kept = self.read()?;
        kept.herds.remove(herd);
        kept.unsure.remove(herd);
        self.write(&kept)
    }

    /// As [`Grants::leave_out`], of all of `herds` at once, running `begin` once
    /// that can hardly fail anymore. Nothing is dropped when `begin` fails.
    pub fn leave_out_once_begun(
        &self,
        herds: &[String],
        begin: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let _held = self.lock()?;
        let before = self.read()?;
        let mut kept = before.clone();
        for herd in herds {
            kept.herds.remove(herd);
            kept.unsure.remove(herd);
        }
        if kept == before {
            return begin();
        }
        crate::joined::write_replacing_after(&self.path, &serde_json::to_string(&kept)?, begin)
    }

    /// Forgets the grants that `events` of `herd`'s log clear. One this feed
    /// took is ended by nothing else in the log.
    pub fn end_cleared(&self, herd: &str, events: &[Event]) -> Result<()> {
        let mut cleared = (events.iter())
            .map(|event| &event.body)
            .filter(|body| body["kind"] == "reservation.cleared")
            .peekable();
        if cleared.peek().is_none() {
            return Ok(());
        }
        let _held = self.lock()?;
        let before = self.read()?;
        let mut kept = before.clone();
        if let Some(names) = kept.herds.get_mut(herd) {
            for body in cleared {
                let member = body["member"].as_str().unwrap_or_default();
                let ends = |grant: &Grant| body["host"] == *grant.host && body["at"] == *grant.at;
                if names.get(member).is_some_and(ends) {
                    names.remove(member);
                }
            }
        }
        match kept == before {
            true => Ok(()),
            false => self.write(&kept),
        }
    }

    /// Forgets each name this feed took in `herd` and published that `state`,
    /// its log's, lacks and another machine may have cleared, where compaction
    /// dropped the event that would tell. `loopherd release` leaves a live one.
    fn end_maybe_cleared(&self, herd: &str, state: &Value, now: SystemTime) -> Result<()> {
        let _held = self.lock()?;
        let before = self.read()?;
        let mut kept = before.clone();
        if let Some(names) = kept.herds.get_mut(herd) {
            names.retain(|member, grant| {
                let taken = grant.reservation(member, now);
                let may_be_cleared = !taken.live && !taken.dated_ahead;
                let lacks = state["reservations"][member.as_str()].is_null();
                !(grant.taken && !grant.unpublished && lacks && may_be_cleared)
            });
        }
        match kept == before {
            true => Ok(()),
            false => self.write(&kept),
        }
    }

    /// Publishes the names this machine's feed took in `herd` by itself that
    /// `log` lacks, less those whose member started, as its record holds the
    /// name, and those `log` holds as another machine's; then keeps those and
    /// what `log` holds of the herd's reservations. For the one runner that
    /// grants in `herd`, once all it granted is logged and it has read `log`
    /// through `read`. Returns why each name the authority refused for good
    /// stays unpublished.
    pub fn settle(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        ledger: &dyn Ledger,
        writer: &Writer,
        read: u64,
    ) -> Result<Vec<String>> {
        let failed = || format!("read herd {herd}");
        let snapshot = (log.snapshot(herd).map_err(|e| anyhow!(e))).with_context(failed)?;
        let state = snapshot.state;
        // A name cleared in what wasn't read would look dropped by a record, and
        // be published again. Of a herd another machine published or that wasn't
        // shared for a while, that may be anything.
        let read = match self.read()?.knows(herd) {
            true => read,
            false => 0,
        };
        if snapshot.cursor > read {
            let (since, dropped) = match log.read_after(herd, read) {
                Err(LogError::CursorCompacted { compacted, .. }) => {
                    (log.read_after(herd, compacted), true)
                }
                since => (since, false),
            };
            let since = since.map_err(|e| anyhow!(e)).with_context(failed)?;
            self.end_cleared(herd, &since)?;
            if dropped {
                self.end_maybe_cleared(herd, &state, SystemTime::now())?;
            }
        }
        let mut logged = logged(&state);
        let mut refused = vec![];
        let entries = ledger.entries().context("ledger")?;
        let taken = self.read()?.herds.remove(herd).unwrap_or_default();
        let taken: BTreeMap<String, Grant> = (taken.into_iter())
            .filter(|(_, grant)| grant.taken)
            .collect();
        for (member, grant) in &taken {
            if grant.started(entries.get(member), ledger.host()) {
                continue;
            }
            // Granted by the machine that published the herd meanwhile.
            if (logged.get(member)).is_some_and(|held| held.host != grant.host) {
                continue;
            }
            let Grant { card, host, at, .. } = grant;
            let sent = Grant {
                unpublished: false,
                ..grant.clone()
            };
            let held = logged.insert(member.clone(), sent);
            if held.is_some_and(|held| held.host == *host && held.at == *at) {
                continue;
            }
            let body = json!({"kind": "reservation", "member": member, "card": card, "host": host, "at": at});
            // The same each try, so one whose answer was lost lands once, but
            // another once the log has dropped it, which takes a newer event.
            let id = writer.id(&format!("taken-{member}-{at}-{}", snapshot.cursor));
            match log.append(herd, &id, body) {
                Ok(_) => {}
                Err(e) if may_yet_land(&e) => {
                    return Err(anyhow!(e).context(format!("publish {member}'s reservation")));
                }
                Err(e) => refused.push(format!(
                    "publish {member}'s reservation, kept on this machine alone: {e}"
                )),
            }
        }
        // One published after its member's record would hold the name for good.
        let ended: Vec<String> = (logged.iter())
            .filter(|(member, grant)| {
                let record = entries.get(*member);
                let published = &state["ledger"][member.as_str()]["created"];
                grant.started(record, ledger.host())
                    && record.is_some_and(|record| *published == record.created)
            })
            .map(|(member, _)| member.clone())
            .collect();
        for member in ended {
            let grant = logged.remove(&member).expect("listed above");
            let id = writer.id(&format!("started-{member}-{}", grant.at));
            let body = json!({"kind": "reservation.cleared", "member": member, "host": grant.host, "at": grant.at});
            log.append(herd, &id, body)
                .map_err(|e| anyhow!(e).context(format!("end {member}'s reservation")))?;
        }
        let _held = self.lock()?;
        let before = self.read()?;
        let mut kept = before.clone();
        let since = kept.herds.remove(herd).unwrap_or_default();
        // One released here meanwhile isn't brought back.
        logged.retain(|member, grant| !grant.taken || since.contains_key(member));
        let since = (since.into_iter())
            .filter(|(member, grant)| grant.taken && taken.get(member) != Some(grant));
        logged.extend(since);
        // Even with no name, as an entry says every name granted there is known.
        kept.herds.insert(herd.into(), logged);
        kept.unsure.remove(herd);
        if kept != before {
            self.write(&kept)?;
        }
        Ok(refused)
    }

    fn lock(&self) -> Result<Lock> {
        let path = self.path.with_extension("lock");
        let dir = path.parent().expect("a file is in a folder");
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }

    /// What is kept for this authority: nothing of one this machine left.
    fn read(&self) -> Result<Kept> {
        let read = || format!("read {}", self.path.display());
        let kept: Kept = match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).with_context(read)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Kept::default(),
            Err(e) => return Err(e).with_context(read),
        };
        Ok(match kept.url == self.url {
            true => kept,
            false => Kept {
                url: self.url.clone(),
                ..Kept::default()
            },
        })
    }

    fn write(&self, kept: &Kept) -> Result<()> {
        crate::joined::write_replacing_flushed(&self.path, &serde_json::to_string(kept)?)
    }
}

impl Kept {
    /// Whether every name granted in `herd` is in its entry.
    fn knows(&self, herd: &str) -> bool {
        self.herds.contains_key(herd) && !self.unsure.contains(herd)
    }

    /// Who holds `member`, whose record is `record`, by a grant that `holds`.
    /// One of `here`'s own whose member started holds nothing: its record does.
    fn holder(
        &self,
        member: &str,
        record: Option<&AgentRecord>,
        here: Option<&str>,
        now: SystemTime,
        holds: &dyn Fn(&Reservation) -> bool,
    ) -> Option<String> {
        (self.herds.values())
            .filter_map(|names| names.get(member))
            .filter(|grant| !grant.started(record, here))
            .map(|grant| grant.reservation(member, now))
            .find(holds)
            .map(|granted| granted.holder())
    }
}

impl Grant {
    fn reservation<'a>(&'a self, member: &'a str, now: SystemTime) -> Reservation<'a> {
        Reservation::new(member, &self.host, &self.at, now)
    }

    /// Whether `record`, the member's, is of a run `here` started since it took
    /// the name. An unreleased one always is, as no name is taken while such a
    /// record holds it, and the clock may have been set back in between. Another
    /// machine's clock may differ, so its record never tells.
    fn started(&self, record: Option<&AgentRecord>, here: Option<&str>) -> bool {
        let time = |at: &str| humantime::parse_rfc3339(at).ok();
        here == Some(&*self.host)
            && record.is_some_and(|record| {
                let since = || {
                    time(&self.at)
                        .is_some_and(|at| time(&record.created).is_some_and(|began| began >= at))
                };
                record.hosted_elsewhere(here).is_none() && (record.released_at.is_none() || since())
            })
    }
}

/// The reservations a herd's fold holds.
fn logged(state: &Value) -> BTreeMap<String, Grant> {
    let reservations = state["reservations"].as_object().into_iter().flatten();
    reservations
        .filter_map(|(member, body)| {
            let reserved = herd_state::reservation(state, member, SystemTime::UNIX_EPOCH)?;
            let grant = Grant {
                card: body["card"].clone(),
                host: reserved.host.into(),
                at: reserved.at.into(),
                taken: false,
                unpublished: false,
            };
            Some((member.clone(), grant))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::ledger::MemLedger;

    #[test]
    fn releasing_a_name_forgets_its_old_grants_and_keeps_live_ones_and_those_it_left() {
        let dir = tempfile::tempdir().unwrap();
        let grants = Grants::new(dir.path(), "https://cloud.example:443");
        let ledger = MemLedger::default();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(31 * 60);
        for (herd, member, at) in [
            ("alpha", "pr-7", old),
            ("beta", "pr-7", old),
            ("alpha", "pr-8", now),
        ] {
            let asks = Asks::Device("phone");
            let taken = grants.take(&ledger, herd, member, "7", asks, at).unwrap();
            assert!(taken.is_ok(), "{taken:?}");
        }

        let left = BTreeSet::from(["beta"]);
        let ended = grants.forget("pr-7", &left, now).unwrap();
        let live = grants.forget("pr-8", &BTreeSet::new(), now).unwrap();

        assert_eq!(ended, [("alpha".to_string(), "phone".to_string())]);
        assert_eq!(live, []);
        let held = |member| grants.holder(&ledger, member, now, &|_| true).unwrap();
        assert!(held("pr-7").is_some_and(|by| by.starts_with("phone since ")));
        assert_eq!(held("pr-8").as_deref(), Some("phone"));
    }

    #[test]
    fn grants_of_an_authority_this_machine_left_hold_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = MemLedger::default();
        let now = SystemTime::now();
        let ask = |url: &str, asks| {
            let grants = Grants::new(dir.path(), url);
            grants
                .take(&ledger, "alpha", "pr-7", "7", asks, now)
                .unwrap()
        };

        assert!(ask("https://old.example:443", Asks::Device("phone")).is_ok());
        let held = ask("https://old.example:443", Asks::Device("desk"));
        assert_eq!(held, Err("phone".to_string()));
        assert!(ask("https://new.example:443", Asks::Device("desk")).is_ok());
    }

    #[test]
    fn grants_kept_under_another_spelling_of_the_authority_still_hold() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("authority")).unwrap();
        let grant = json!({"card": "7", "host": "phone", "at": "2026-12-01T10:00:00Z"});
        let kept = json!({"url": "https://Cloud.Example:443", "herds": {"alpha": {"pr-7": grant}}});
        std::fs::write(dir.path().join("authority/grants.json"), kept.to_string()).unwrap();

        let grants = Grants::new(dir.path(), "https://cloud.example:443");

        assert!(grants.has("alpha").unwrap());
    }
}
