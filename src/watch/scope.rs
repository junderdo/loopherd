//! The herds and ungrouped members a shepherd's watch reads (D336).

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, bail};

use crate::context::{SHEPHERD, shepherd_named, valid_shepherd_name};
use crate::herd::Paths;
use crate::ledger::AgentRecord;
use crate::report::Mailboxes;

use super::WatchLocks;

/// The mark every shepherd's watch shares, holding a `<herd> <shepherd>` line
/// for each herd last read as naming one, so while a herd's file is
/// broken every watch, live or just started, gives the herd to one shepherd.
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
    /// Each herd whose key couldn't be read on the last poll, and what was
    /// wrong, so each problem is warned of once a streak.
    unread: HashMap<String, Unread>,
}

/// Who has a herd whose key can't be read.
#[derive(PartialEq)]
struct Unread {
    shepherd: String,
    /// Set when that shepherd's watch isn't known to run, saying so.
    unwatched: Option<String>,
}

impl Scope {
    /// Fails on a narrowed herd another shepherd's file names.
    pub(super) fn start(
        name: String,
        narrowed: &[String],
        paths: Option<&Paths>,
        mailboxes: &dyn Mailboxes,
        locks: &WatchLocks,
        warn: &mut dyn FnMut(&str),
    ) -> Result<Scope> {
        let mut scope = Scope {
            name,
            narrowed: narrowed.to_vec(),
            keyed: BTreeMap::new(),
            recorded: BTreeMap::new(),
            unrecorded: None,
            unread: HashMap::new(),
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
        scope.refresh(paths, mailboxes, locks, warn);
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
    /// herds. Only the key is read, as this runs every poll. A herd whose key
    /// can't be read keeps the shepherd any watch last read, warning once a
    /// streak when that is a named one, and whenever that shepherd's watch is
    /// found not running; unlisted herd files keep every key, as the unled
    /// checks warn of them. Records a change in [`LAST_KNOWN`].
    pub(super) fn refresh(
        &mut self,
        paths: Option<&Paths>,
        mailboxes: &dyn Mailboxes,
        locks: &WatchLocks,
        warn: &mut dyn FnMut(&str),
    ) {
        let Some((paths, names)) =
            paths.and_then(|p| p.definitions.names().ok().map(|names| (p, names)))
        else {
            return;
        };
        self.keyed.retain(|herd, _| names.contains(herd));
        let mut unread = vec![];
        for herd in names {
            match crate::herd::shepherd_key(paths, &herd) {
                Some(Some(key)) => {
                    self.keyed.insert(herd, shepherd_named(Some(&key)));
                }
                Some(None) => {
                    self.keyed.remove(&herd);
                }
                None => unread.push(herd),
            }
        }
        if !unread.is_empty() || self.keyed != self.recorded {
            let shared = self.share(&unread, mailboxes);
            self.refused(shared.err(), warn);
        }
        self.warn_unread(unread, locks, warn);
    }

    /// Takes each `unread` herd's shepherd from [`LAST_KNOWN`] where another
    /// watch changed it, then records `keyed` there if it differs.
    fn share(&mut self, unread: &[String], mailboxes: &dyn Mailboxes) -> Result<()> {
        if !unread.is_empty() {
            self.adopt(last_known(mailboxes)?, unread);
            if self.keyed == self.recorded {
                return Ok(());
            }
        }
        // Held from the read to the write, so neither of two watches undoes the other's change.
        let mark = mailboxes
            .marks()
            .hold(LAST_KNOWN.0, LAST_KNOWN.1, crate::lock::BRIEF)?;
        if !unread.is_empty() {
            self.adopt(parse(mark.read()?), unread);
        }
        let text: String = (self.keyed.iter())
            .map(|(herd, shepherd)| format!("{herd} {shepherd}\n"))
            .collect();
        mark.write(&text)?;
        self.recorded = self.keyed.clone();
        Ok(())
    }

    /// Only a change since `recorded` is taken: a herd the mark never held may
    /// be one this watch read but couldn't record.
    fn adopt(&mut self, marked: BTreeMap<String, String>, unread: &[String]) {
        for herd in unread {
            match marked.get(herd) {
                now if now == self.recorded.get(herd) => {}
                Some(shepherd) => {
                    self.keyed.insert(herd.clone(), shepherd.clone());
                }
                None => {
                    self.keyed.remove(herd);
                }
            }
        }
        self.recorded = marked;
    }

    fn warn_unread(&mut self, herds: Vec<String>, locks: &WatchLocks, warn: &mut dyn FnMut(&str)) {
        let mut unread = HashMap::new();
        for herd in herds {
            let shepherd = self.of(&herd).to_string();
            let unwatched = match shepherd == self.name {
                true => None,
                false => match locks.shepherd_watched(&shepherd) {
                    Ok(true) => None,
                    Ok(false) => Some(
                        "has no watch running on this machine, so no shepherd's watch reads the \
                         herd here"
                            .to_string(),
                    ),
                    Err(e) => Some(format!(
                        "may have no watch running on this machine ({e:#}), so the herd may go \
                         unread here"
                    )),
                },
            };
            let now = Unread {
                shepherd,
                unwatched,
            };
            let before = self.unread.get(&herd);
            let moved = before.is_none_or(|b| b.shepherd != now.shepherd);
            let shepherd = &now.shepherd;
            match &now.unwatched {
                Some(why) if before != Some(&now) => warn(&format!(
                    "warning: herd {herd}'s shepherd can't be read, and {shepherd}, last known as \
                     its shepherd, {why} until one runs or the file is fixed"
                )),
                None if moved && shepherd != SHEPHERD => warn(&format!(
                    "warning: herd {herd}'s shepherd can't be read, so this watch keeps reading \
                     it as {shepherd}'s"
                )),
                _ => {}
            }
            unread.insert(herd, now);
        }
        self.unread = unread;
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
    Ok(parse(mailboxes.marks().read(LAST_KNOWN.0, LAST_KNOWN.1)?))
}

fn parse(mark: Option<String>) -> BTreeMap<String, String> {
    mark.unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, shepherd)| valid_shepherd_name(shepherd))
        .map(|(herd, shepherd)| (herd.to_string(), shepherd.to_string()))
        .collect()
}
