//! The shepherds over the herd files and whether each runs, for `status` and
//! the herd view. A shepherd is no member: it is in no ledger.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::authority::{Herds, ShepherdRecord};
use crate::context::{SHEPHERD, shepherd_named};
use crate::herd_view::{Shepherd, ShepherdState, View};
use crate::herdr::{Agent, AgentStatus, Herdr};
use crate::process::Procs;
use crate::shepherd_pane::{Live, Sighting, sight};
use crate::status::{aligned, widths};
use crate::watch::WatchLocks;

/// Where a read finds the shepherds, and how it checks them.
pub struct Shepherds<'a> {
    /// This machine's own herd files; `None` where only followed herds are read.
    pub herds: Option<&'a dyn Herds>,
    /// The shepherd over each herd this machine follows.
    pub followed: &'a BTreeMap<String, String>,
    /// `None` on a machine that can't check them, as one joined to another's
    /// authority can't (D351), so each reads `unknown`.
    pub checks: Option<Checks<'a>>,
}

pub struct Checks<'a> {
    /// The default shepherd's record, beside which the named ones' are kept.
    pub record: &'a dyn ShepherdRecord,
    pub procs: &'a dyn Procs,
}

impl Shepherds<'_> {
    /// Each shepherd a readable herd file, or a followed herd, belongs to, the default first, then
    /// by name. `agents` is the caller's own read of herdr, `None` when it failed.
    pub fn read(&self, herdr: &dyn Herdr, agents: Option<&[Agent]>) -> Vec<Shepherd> {
        let socket = OnceCell::new();
        let socket = || socket.get_or_init(|| herdr.socket()).clone();
        self.scopes()
            .into_iter()
            .map(|(name, herds)| Shepherd {
                state: self.state(&name, agents, &socket),
                name,
                herds,
                watched: None,
            })
            .collect()
    }

    /// Each shepherd's herds. Only the `shepherd` key is read, as the view
    /// reads this every poll. `shepherd` sorts before every `shepherd-<name>`.
    fn scopes(&self) -> BTreeMap<String, Vec<String>> {
        let mut scopes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(files) = self.herds {
            for herd in files.names().unwrap_or_default() {
                if let Some(key) = crate::herd::shepherd_key_in(files, &herd) {
                    let name = shepherd_named(key.as_deref());
                    scopes.entry(name).or_default().push(herd);
                }
            }
        }
        for (herd, name) in self.followed {
            scopes.entry(name.clone()).or_default().push(herd.clone());
        }
        scopes.values_mut().for_each(|herds| herds.sort());
        scopes
    }

    fn state(
        &self,
        name: &str,
        agents: Option<&[Agent]>,
        socket: &dyn Fn() -> Option<PathBuf>,
    ) -> ShepherdState {
        let (Some(agents), Some(checks)) = (agents, &self.checks) else {
            return ShepherdState::Unknown;
        };
        let named = (name != SHEPHERD).then(|| checks.record.of(name));
        let record = named.as_deref().unwrap_or(checks.record);
        match sight(agents, socket, checks.procs, record) {
            Ok(Sighting::Told(Live::Here(pane))) => {
                let agent = agents.iter().find(|a| a.pane_id == pane);
                ShepherdState::Live {
                    status: agent.map_or(AgentStatus::Unknown, |a| a.status),
                    pane,
                }
            }
            Ok(Sighting::Told(Live::Elsewhere(place))) => ShepherdState::Elsewhere {
                pane: place.pane,
                socket: place.socket,
            },
            Ok(Sighting::Told(Live::Gone)) => ShepherdState::NotLive,
            // Telling would take a herdr call per shepherd, and `s` makes it.
            Ok(Sighting::InShell { .. }) | Err(_) => ShepherdState::Unknown,
        }
    }
}

/// Fills whether each shepherd's watch holds its lock, `None` when that can't be read.
pub fn mark_watched(view: &mut View, locks: &WatchLocks) {
    for shepherd in &mut view.shepherds {
        shepherd.watched = locks.shepherd_watched(&shepherd.name).ok();
    }
}

pub fn label(shepherd: &Shepherd) -> &'static str {
    match &shepherd.state {
        ShepherdState::Live { status, .. } => status.as_str(),
        ShepherdState::Elsewhere { .. } => "live elsewhere",
        ShepherdState::NotLive => "not live",
        ShepherdState::Unknown => "unknown",
    }
}

pub fn herd_count(shepherd: &Shepherd) -> String {
    match shepherd.herds.len() {
        1 => "1 herd".into(),
        n => format!("{n} herds"),
    }
}

/// Where it runs, blank when that isn't known.
pub fn place(shepherd: &Shepherd) -> String {
    match &shepherd.state {
        ShepherdState::Live { pane, .. } => pane.clone(),
        ShepherdState::Elsewhere { pane, socket } => format!("{pane} on {}", socket.display()),
        ShepherdState::NotLive | ShepherdState::Unknown => String::new(),
    }
}

/// `status`'s section, empty with no shepherds.
pub fn text(shepherds: &[Shepherd]) -> String {
    let rows: Vec<Vec<String>> = shepherds
        .iter()
        .map(|s| vec![s.name.clone(), label(s).into(), herd_count(s), place(s)])
        .collect();
    let widths = widths(&rows);
    let header = (!rows.is_empty()).then(|| "shepherds\n".to_string());
    let lines = rows
        .iter()
        .map(|row| format!("  {}\n", aligned(row, &widths)));
    header.into_iter().chain(lines).collect()
}
