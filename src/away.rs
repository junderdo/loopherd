//! What a herd's fold says of the hosts its members run on: whether each
//! is connected, and the steps waiting for one that isn't (D328 item 8).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};

use crate::broker::Elsewhere;
use crate::ledger::Ledger;

/// One herd's fold's `hosts` and `waiting`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Away {
    /// Each host the fold says is disconnected.
    disconnected: BTreeMap<String, Disconnected>,
    waiting: BTreeMap<String, Wait>,
}

/// A host the fold says is disconnected.
#[derive(Debug, Clone, PartialEq)]
struct Disconnected {
    since: String,
    /// It still publishes the herd, so its loopherd is too old to connect.
    out_of_date: bool,
}

/// Each herd's [`Away`], and when they were read from the authority, when
/// that wasn't just now. A herd's member reads only its own herd's, since
/// serve stops publishing a host to a herd left with no member on it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HerdsAway {
    herds: BTreeMap<String, Away>,
    stale_since: Option<String>,
    hosted_elsewhere: Vec<HostedHerd>,
    warnings: Vec<String>,
}

/// The authority couldn't be reached at all, so no other herd can be read
/// from it either.
#[derive(Debug)]
pub struct Unreached(pub String);

impl std::fmt::Display for Unreached {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreached {}

/// A herd another device publishes to the authority this machine serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostedHerd {
    pub herd: String,
    pub host: String,
    /// When its host disconnected, while it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable_since: Option<String>,
    /// Whether it is disconnected only because its loopherd looks out of date.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub out_of_date: bool,
}

impl HostedHerd {
    pub fn text(&self) -> String {
        let HostedHerd { herd, host, .. } = self;
        match &self.unreachable_since {
            Some(since) => {
                let unreachable = unreachable(host, since, self.out_of_date);
                format!("{herd}: hosted {unreachable}")
            }
            None => format!("{herd}: hosted on {host}"),
        }
    }
}

/// A step the herd's host left for a member until its host comes back.
#[derive(Debug, Clone, PartialEq)]
pub struct Wait {
    pub step: String,
    pub host: String,
}

impl Away {
    pub fn of(state: &Value) -> Away {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let hosts = state["hosts"].as_object().into_iter().flatten();
        let disconnected = hosts
            .filter(|(_, host)| host["connected"] == false)
            .map(|(name, host)| {
                let disconnected = Disconnected {
                    since: text(&host["since"]),
                    out_of_date: host["out_of_date"] == true,
                };
                (name.clone(), disconnected)
            })
            .collect();
        let waits = state["waiting"].as_object().into_iter().flatten();
        let waiting = waits
            .map(|(member, wait)| {
                let wait = Wait {
                    step: text(&wait["step"]),
                    host: text(&wait["host"]),
                };
                (member.clone(), wait)
            })
            .collect();
        Away {
            disconnected,
            waiting,
        }
    }

    /// When `host` disconnected, while the fold says it is.
    pub fn disconnected_since(&self, host: &str) -> Option<&str> {
        self.disconnected.get(host).map(|d| d.since.as_str())
    }

    /// Whether `host` is disconnected only because its loopherd looks out of date.
    pub fn out_of_date(&self, host: &str) -> bool {
        self.disconnected.get(host).is_some_and(|d| d.out_of_date)
    }

    pub fn waiting(&self, member: &str) -> Option<&Wait> {
        self.waiting.get(member)
    }
}

/// What a listing says of a herd last synced at `since`, while the authority can't be reached.
pub fn stale_text(since: &str) -> String {
    format!("stale since {since}")
}

impl HerdsAway {
    pub fn insert(&mut self, herd: &str, away: Away) {
        self.herds.insert(herd.to_string(), away);
    }

    pub fn herd(&self, herd: &str) -> Option<&Away> {
        self.herds.get(herd)
    }

    /// These, read from folds last synced `since`, while the authority can't be reached.
    pub fn stale(self, since: String) -> HerdsAway {
        HerdsAway {
            stale_since: Some(since),
            ..self
        }
    }

    /// The herds other devices publish to the authority this machine serves.
    pub fn hosted_elsewhere(&self) -> &[HostedHerd] {
        &self.hosted_elsewhere
    }

    pub fn stale_since(&self) -> Option<&str> {
        self.stale_since.as_deref()
    }

    /// Why some hosts' states couldn't be read, one line each.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Warns of `error`; returns whether another herd may still be read.
    fn unread(&mut self, error: &anyhow::Error) -> bool {
        self.warnings.push(format!(
            "warning: read which hosts are connected: {error:#}"
        ));
        !error.is::<Unreached>()
    }
}

pub fn waiting_line(step: &str, member: &str, host: &str, since: &str) -> String {
    format!("waiting: {step} for {member}, {host} disconnected since {since}")
}

/// A member's status while its host is disconnected.
pub fn unreachable(host: &str, since: &str, out_of_date: bool) -> String {
    match out_of_date {
        true => format!("on {host}, which looks out of date; update loopherd there"),
        false => format!("on {host}, unreachable since {since}"),
    }
}

/// The body that records `wait` for `member` in a herd's log, or clears it.
pub fn wait_body(member: &str, wait: Option<&Wait>) -> Value {
    match wait {
        Some(Wait { step, host }) => {
            json!({"kind": "wait.set", "member": member, "step": step, "host": host})
        }
        None => json!({"kind": "wait.cleared", "member": member}),
    }
}

/// What the logs of the herds with an unretired member on another host hold
/// of their hosts, `only` herd's when given, and without `only` the herds
/// other devices publish here. A log that can't be read is warned of and
/// holds no host disconnected, so its members read as they did before.
pub fn read(
    elsewhere: Option<&dyn Elsewhere>,
    ledger: &dyn Ledger,
    only: Option<&str>,
) -> HerdsAway {
    let mut away = HerdsAway::default();
    let (Some(elsewhere), Ok(entries)) = (elsewhere, ledger.entries()) else {
        return away;
    };
    if only.is_none() {
        match elsewhere.hosted_elsewhere() {
            Ok(hosted) => away.hosted_elsewhere = hosted,
            Err(e) if away.unread(&e) => {}
            Err(_) => return away,
        }
    }
    let here = ledger.host();
    let elsewhere_members = entries
        .values()
        .filter(|r| !r.retired && r.hosted_elsewhere(here).is_some());
    let herds: BTreeSet<&str> = elsewhere_members
        .filter_map(|r| r.herd.as_deref())
        .filter(|herd| only.is_none_or(|only| only == *herd))
        .collect();
    for herd in herds {
        match elsewhere.away(herd) {
            Ok(read) => away.insert(herd, read),
            Err(e) if away.unread(&e) => {}
            Err(_) => break,
        }
    }
    away
}
