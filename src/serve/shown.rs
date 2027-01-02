//! The log as `serve` shows it to clients: without this machine's private herds (D508 item 10).

use std::sync::Arc;

use serde_json::Value;

use crate::herd_log::{Appended, Event, HerdLog, LogError, Snapshot};
use crate::host_loop::requests::LastPublishers;
use crate::share::CantTell;

/// Whether this machine keeps a herd private, so that no client may see it or write to it.
pub type KeepsPrivate = Box<dyn Fn(&str) -> anyhow::Result<bool> + Send + Sync>;

/// A log that answers about a private herd as about one it never held.
pub struct Shown {
    pub log: Arc<dyn HerdLog>,
    pub keeps_private: KeepsPrivate,
    pub publishers: LastPublishers,
}

impl Shown {
    /// A device that published a herd of that name first keeps it (D508 item 7).
    fn hides(&self, herd: &str) -> Result<bool, LogError> {
        // Its own words may quote config.toml, which never leaves this machine.
        let private =
            (self.keeps_private)(herd).map_err(|_| LogError::Internal(CantTell.to_string()))?;
        Ok(private && !published_by_device(&*self.log, &self.publishers, herd)?)
    }

    fn shown(&self, herd: &str) -> Result<&dyn HerdLog, LogError> {
        match self.hides(herd)? {
            true => Err(LogError::UnknownHerd(herd.into())),
            false => Ok(&*self.log),
        }
    }
}

/// Whether a device publishes `herd` to `log` and hasn't removed it.
pub fn published_by_device(
    log: &dyn HerdLog,
    publishers: &LastPublishers,
    herd: &str,
) -> Result<bool, LogError> {
    Ok(publishers.device(log, herd)?.is_some() && !log.snapshot(herd)?.state["herd"].is_null())
}

/// The device that publishes `herd` to `log` now, if that can be told.
pub fn device_publishing(log: &dyn HerdLog, herd: &str) -> Option<String> {
    let publishers = LastPublishers::default();
    match published_by_device(log, &publishers, herd) {
        Ok(true) => publishers.device(log, herd).ok().flatten(),
        _ => None,
    }
}

impl HerdLog for Shown {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        match self.shown(herd)?.append(herd, write_id, body) {
            // Naming the herd in the way would tell of a private one.
            Err(LogError::CaseTwin { held, .. }) if self.hides(&held)? => {
                Err(LogError::BadHerdName(herd.into()))
            }
            appended => appended,
        }
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        self.shown(herd)?.read_after(herd, cursor)
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        self.shown(herd)?.snapshot(herd)
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        let mut shown = vec![];
        for herd in self.log.herds()? {
            if !self.hides(&herd)? {
                shown.push(herd);
            }
        }
        Ok(shown)
    }

    fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
        self.shown(herd)?.compact(herd, through)
    }
}
