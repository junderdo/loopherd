//! The herds and ungrouped members a shepherd's watch reads (D336).

use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, bail};

use crate::context::{SHEPHERD, shepherd_named, valid_shepherd_name};
use crate::herd::Paths;
use crate::ledger::AgentRecord;
use crate::report::Mailboxes;

/// The mark every shepherd's watch shares, holding a `<herd> <shepherd>` line
/// for each herd last read as naming one, so a watch started while a herd's
/// file is broken gives the herd to the shepherd the live watches do.
const LAST_KNOWN: (&str, &str) = ("watch", "shepherds");

/// What `name`'s watch reads: each herd whose file names it, the default's
/// being every herd naming none, narrowed to `narrowed` unless that is empty.
pub(super) struct Scope {
    pub(super) name: String,
    narrowed: Vec<String>,
    /// Each herd whose file names a shepherd, and that shepherd.
    keyed: BTreeMap<String, String>,
    /// `keyed` as [`LAST_KNOWN`] last held it, read or written by this watch.
    recorded: BTreeMap<String, String>,
    /// Why [`LAST_KNOWN`] was last refused, warned once a streak.
    unrecorded: Option<String>,
    /// Herds whose key couldn't be read on the last poll, warned once a streak.
    unread: HashSet<String>,
}

impl Scope {
    /// Fails on a narrowed herd another shepherd's file names.
    pub(super) fn start(
        name: String,
        narrowed: &[String],
        paths: Option<&Paths>,
        mailboxes: &dyn Mailboxes,
        warn: &mut dyn FnMut(&str),
    ) -> Result<Scope> {
        let mut scope = Scope {
            name,
            narrowed: narrowed.to_vec(),
            keyed: BTreeMap::new(),
            recorded: BTreeMap::new(),
            unrecorded: None,
            unread: HashSet::new(),
        };
        if let Some(paths) = paths {
            paths.definitions.names()?;
            match last_known(mailboxes) {
                Ok(known) => {
                    scope.keyed = known.clone();
                    scope.recorded = known;
                }
                Err(e) => scope.refused(Some(e), warn),
            }
        }
        scope.refresh(paths, mailboxes, warn);
        if let Some(other) = narrowed.iter().find(|h| scope.of(h) != scope.name) {
            bail!(
                "herd {other} is {}'s, so {}'s watch can't read it",
                scope.of(other),
                scope.name
            );
        }
        Ok(scope)
    }

    /// Re-reads each herd's key, so a split since the last poll moves its
    /// herds. Only the key is read, as this runs every poll. A herd whose
    /// key can't be read keeps the shepherd it had, warning once a streak
    /// when that is a named one; unlisted herd files keep every key, as the
    /// unled checks warn of them. Records a change in [`LAST_KNOWN`].
    pub(super) fn refresh(
        &mut self,
        paths: Option<&Paths>,
        mailboxes: &dyn Mailboxes,
        warn: &mut dyn FnMut(&str),
    ) {
        let Some(names) = paths.and_then(|p| p.definitions.names().ok().map(|n| (p, n))) else {
            return;
        };
        let (paths, names) = names;
        self.keyed.retain(|herd, _| names.contains(herd));
        let mut unread = HashSet::new();
        for herd in names {
            match crate::herd::shepherd_key(paths, &herd) {
                Some(Some(key)) => {
                    self.keyed.insert(herd, shepherd_named(Some(&key)));
                }
                Some(None) => {
                    self.keyed.remove(&herd);
                }
                None => {
                    if self.keyed.contains_key(&herd) && !self.unread.contains(&herd) {
                        warn(&format!(
                            "warning: herd {herd}'s shepherd can't be read, so this watch keeps \
                             reading it as {}'s",
                            self.of(&herd)
                        ));
                    }
                    unread.insert(herd);
                }
            }
        }
        self.unread = unread;
        if self.keyed != self.recorded {
            let written = record(mailboxes, &self.keyed);
            if written.is_ok() {
                self.recorded = self.keyed.clone();
            }
            self.refused(written.err(), warn);
        }
    }

    fn refused(&mut self, error: Option<anyhow::Error>, warn: &mut dyn FnMut(&str)) {
        let problem = error.map(|e| {
            format!(
                "warning: {e:#}; until this mark can be kept, a watch started while a herd's file \
                 is broken may read the herd as the default shepherd's"
            )
        });
        super::warn_once(&mut self.unrecorded, problem, warn);
    }

    pub(super) fn herd(&self, herd: &str) -> bool {
        (self.narrowed.is_empty() || self.narrowed.iter().any(|h| h == herd))
            && self.of(herd) == self.name
    }

    /// Whether a member in no herd is this watch's: the shepherd `add` or
    /// `spawn` recorded on it, and an unrecorded one is the default's.
    pub(super) fn ungrouped(&self, entry: Option<&AgentRecord>) -> bool {
        let recorded = entry.and_then(|e| e.shepherd.as_deref());
        self.narrowed.is_empty() && recorded.unwrap_or(SHEPHERD) == self.name
    }

    fn of(&self, herd: &str) -> &str {
        self.keyed.get(herd).map_or(SHEPHERD, String::as_str)
    }
}

/// Each herd [`LAST_KNOWN`] holds, and its shepherd.
fn last_known(mailboxes: &dyn Mailboxes) -> Result<BTreeMap<String, String>> {
    let text = mailboxes.marks().read(LAST_KNOWN.0, LAST_KNOWN.1)?;
    Ok(text
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, shepherd)| valid_shepherd_name(shepherd))
        .map(|(herd, shepherd)| (herd.to_string(), shepherd.to_string()))
        .collect())
}

fn record(mailboxes: &dyn Mailboxes, keyed: &BTreeMap<String, String>) -> Result<()> {
    let text: String = keyed.iter().map(|(h, s)| format!("{h} {s}\n")).collect();
    mailboxes.marks().write(LAST_KNOWN.0, LAST_KNOWN.1, &text)
}
