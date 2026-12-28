//! The names granted in the herds this machine publishes, kept here so its
//! own feed can check them while the authority or `loopherd host` is down
//! (D508 item 16, D510). Only this machine grants names in those herds:
//! `loopherd host` to the machines that ask, and this feed to itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use crate::herd_log::{HerdLog, LogError};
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
    /// This machine's feed took it by itself, and its herd's log doesn't have it yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unpublished: bool,
}

/// Each herd's grants by member. A herd's are its log's reservations as last
/// read, and what was granted since.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Kept {
    url: String,
    herds: BTreeMap<String, BTreeMap<String, Grant>>,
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
    /// another machine, by a grant in any herd or an unreleased record.
    pub fn take(
        &self,
        ledger: &dyn Ledger,
        herd: &str,
        member: &str,
        card: &str,
        asks: Asks,
        now: SystemTime,
    ) -> Result<Result<String, String>> {
        let (host, unpublished) = match asks {
            Asks::Device(device) => (device, false),
            Asks::ThisFeed(label) => (label, true),
        };
        let _held = self.lock()?;
        let mut kept = self.read()?;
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
            unpublished,
        };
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

    /// Whether this machine's feed took a name in `herd` that its log doesn't have yet.
    pub fn has_unpublished(&self, herd: &str) -> Result<bool> {
        let kept = self.read()?;
        let names = kept.herds.get(herd);
        Ok(names.is_some_and(|names| names.values().any(|grant| grant.unpublished)))
    }

    /// Publishes the names this machine's feed took in `herd` by itself, less
    /// those whose member started, as its record holds the name; then keeps
    /// what `log` holds of the herd's reservations. For the one runner that
    /// grants in `herd`, once all it granted is logged. Returns why each name
    /// the authority refused for good stays unpublished.
    pub fn settle(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        ledger: &dyn Ledger,
        writer: &Writer,
    ) -> Result<Vec<String>> {
        let state = match log.snapshot(herd) {
            Ok(snapshot) => snapshot.state,
            Err(LogError::UnknownHerd(_)) => return Ok(vec![]),
            Err(e) => return Err(anyhow!(e).context(format!("read herd {herd}"))),
        };
        let mut logged = logged(&state);
        let mut refused = vec![];
        let entries = ledger.entries().context("ledger")?;
        let taken = self.read()?.herds.remove(herd).unwrap_or_default();
        let taken: BTreeMap<String, Grant> = (taken.into_iter())
            .filter(|(_, grant)| grant.unpublished)
            .collect();
        for (member, grant) in &taken {
            if grant.started(entries.get(member), ledger.host()) {
                continue;
            }
            let Grant { card, host, at, .. } = grant;
            let body = json!({"kind": "reservation", "member": member, "card": card, "host": host, "at": at});
            // The same each try, so one whose answer was lost lands once.
            let id = writer.id(&format!("taken-{member}-{at}"));
            match log.append(herd, &id, body) {
                Ok(_) => {
                    let unpublished = false;
                    logged.insert(
                        member.clone(),
                        Grant {
                            unpublished,
                            ..grant.clone()
                        },
                    );
                }
                Err(e) if may_yet_land(&e) => {
                    return Err(anyhow!(e).context(format!("publish {member}'s reservation")));
                }
                Err(e) => refused.push(format!("publish {member}'s reservation, dropped: {e}")),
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
        let since = (since.into_iter())
            .filter(|(member, grant)| grant.unpublished && taken.get(member) != Some(grant));
        logged.extend(since);
        if !logged.is_empty() {
            kept.herds.insert(herd.into(), logged);
        }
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

    /// Whether `record`, the member's, is of a run `here` started since it
    /// took the name. Another machine's clock may differ, so its never tells.
    fn started(&self, record: Option<&AgentRecord>, here: Option<&str>) -> bool {
        let time = |at: &str| humantime::parse_rfc3339(at).ok();
        here == Some(&*self.host)
            && record.is_some_and(|record| {
                record.hosted_elsewhere(here).is_none()
                    && time(&self.at)
                        .is_some_and(|at| time(&record.created).is_some_and(|began| began >= at))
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
        let held = ask("https://old.example:443", Asks::ThisFeed("laptop"));
        assert_eq!(held, Err("phone".to_string()));
        assert!(ask("https://new.example:443", Asks::ThisFeed("laptop")).is_ok());
    }
}
