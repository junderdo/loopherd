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
    /// Why no shepherd's watch may be reading it.
    problem: Option<String>,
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
                    let known = known.unwrap_or_default();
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
    /// can't be read keeps the shepherd any watch last read, with a warning
    /// ([`Self::warn_unread`]); unlisted herd files keep every key, as the
    /// unled checks warn of them. Keeps [`LAST_KNOWN`] at what was read.
    pub(super) fn refresh(
        &mut self,
        paths: Option<&Paths>,
        mailboxes: &dyn Mailboxes,
        locks: &WatchLocks,
        warn: &mut dyn FnMut(&str),
    ) {
        let Some(paths) = paths else { return };
        let Some(mut unread) = self.read_keys(paths) else {
            return;
        };
        let shared = self.share(paths, &mut unread, mailboxes);
        self.refused(shared.err(), warn);
        self.warn_unread(unread, locks, warn);
    }

    /// Reads each herd's key into `keyed` and returns the herds whose key
    /// can't be read; `None`, changing nothing, when the herds can't be listed.
    fn read_keys(&mut self, paths: &Paths) -> Option<Vec<String>> {
        let names = paths.definitions.names().ok()?;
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
        Some(unread)
    }

    /// Takes each `unread` herd's shepherd from [`LAST_KNOWN`] where another
    /// watch changed it, and rewrites the mark where it differs from `keyed`.
    /// It is compared on every poll, as a mark left stale while the files are
    /// readable would later pass for another watch's newer reading.
    fn share(
        &mut self,
        paths: &Paths,
        unread: &mut Vec<String>,
        mailboxes: &dyn Mailboxes,
    ) -> Result<()> {
        if unread.is_empty()
            && let Ok(marked) = last_known(mailboxes)
            && marked.unwrap_or_default() == self.keyed
        {
            self.recorded = self.keyed.clone();
            return Ok(());
        }
        let mark = mailboxes
            .marks()
            .hold(LAST_KNOWN.0, LAST_KNOWN.1, crate::lock::BRIEF)?;
        // Read again under the lock, so a slower watch never puts an older key back.
        if let Some(now) = self.read_keys(paths) {
            *unread = now;
        }
        match mark.read() {
            Ok(text) => self.adopt(text.as_deref().map(parse), unread),
            // With every key read, nothing in the mark is needed: replace it.
            Err(_) if unread.is_empty() => {}
            Err(e) => return Err(e),
        }
        if self.keyed != self.recorded || unread.is_empty() {
            let text: String = (self.keyed.iter())
                .map(|(herd, shepherd)| format!("{herd} {shepherd}\n"))
                .collect();
            mark.write(&text)?;
            self.recorded = self.keyed.clone();
        }
        Ok(())
    }

    /// Only a change since `recorded` is taken: a herd the mark never held may
    /// be one this watch read but couldn't record. A missing mark is no
    /// change either, as a watch that unkeys the last herd leaves an empty one.
    fn adopt(&mut self, marked: Option<BTreeMap<String, String>>, unread: &[String]) {
        let Some(marked) = marked else {
            self.recorded.clear();
            return;
        };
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

    /// Warns of each herd of `herds`, whose keys can't be read: once a streak
    /// when a named shepherd's watch has it, and each time it is found unread
    /// by any shepherd's watch on this machine.
    fn warn_unread(&mut self, herds: Vec<String>, locks: &WatchLocks, warn: &mut dyn FnMut(&str)) {
        let mut unread = HashMap::new();
        for herd in herds {
            let shepherd = self.of(&herd).to_string();
            let now = Unread {
                problem: self.unread_problem(&herd, &shepherd, locks),
                shepherd,
            };
            let before = self.unread.get(&herd);
            let moved = before.is_none_or(|b| b.shepherd != now.shepherd);
            let shepherd = &now.shepherd;
            let said = match &now.problem {
                Some(problem) => (before != Some(&now)).then(|| problem.clone()),
                None if !moved || shepherd == SHEPHERD => None,
                None if *shepherd == self.name => {
                    Some(format!("so this watch keeps reading it as {shepherd}'s"))
                }
                None => Some(format!(
                    "so it stays {shepherd}'s, whose running watch reads it unless narrowed to \
                     other herds"
                )),
            };
            if let Some(said) = said {
                warn(&format!(
                    "warning: herd {herd}'s shepherd can't be read, {said}"
                ));
            }
            unread.insert(herd, now);
        }
        self.unread = unread;
    }

    /// Why no shepherd's watch on this machine may be reading `herd`, last
    /// known as `shepherd`'s. Another watch's narrowing can't be seen from here.
    fn unread_problem(&self, herd: &str, shepherd: &str, locks: &WatchLocks) -> Option<String> {
        if shepherd == self.name {
            return (!self.herd(herd)).then(|| {
                format!(
                    "and this watch, of {shepherd}, last known as its shepherd, is narrowed to \
                     {}, so no shepherd's watch reads the herd here",
                    self.narrowed.join(", ")
                )
            });
        }
        match locks.shepherd_watched(shepherd) {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "and {shepherd}, last known as its shepherd, has no watch running on this \
                 machine, so no shepherd's watch reads the herd here until one runs or the file \
                 is fixed"
            )),
            Err(e) => Some(format!(
                "and {shepherd}, last known as its shepherd, may have no watch running on this \
                 machine ({e:#}), so the herd may go unread here until one runs or the file is \
                 fixed"
            )),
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

/// Each herd [`LAST_KNOWN`] holds, and its shepherd; `None` when there is no mark.
fn last_known(mailboxes: &dyn Mailboxes) -> Result<Option<BTreeMap<String, String>>> {
    let text = mailboxes.marks().read(LAST_KNOWN.0, LAST_KNOWN.1)?;
    Ok(text.as_deref().map(parse))
}

fn parse(mark: &str) -> BTreeMap<String, String> {
    mark.lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, shepherd)| valid_shepherd_name(shepherd))
        .map(|(herd, shepherd)| (herd.to_string(), shepherd.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::report::FileMailboxes;

    #[test]
    fn a_key_changed_while_a_watch_waited_to_record_it_is_recorded_as_it_is_now() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let reports = dir.path().join("reports");
        let mailboxes = FileMailboxes::at(&reports);
        let locks = WatchLocks::in_dir(&reports);
        let herd = paths.herds_dir().join("prs.toml");
        fs::create_dir_all(paths.herds_dir()).unwrap();
        fs::write(&herd, "").unwrap();
        let (name, warn) = (SHEPHERD.to_string(), &mut |_: &str| {});
        let mut scope = Scope::start(name, &[], Some(&paths), &mailboxes, &locks, warn).unwrap();

        fs::write(&herd, "shepherd = \"old\"\n").unwrap();
        let mut unread = scope.read_keys(&paths).unwrap();
        fs::write(&herd, "shepherd = \"new\"\n").unwrap();
        scope.share(&paths, &mut unread, &mailboxes).unwrap();

        let mark = fs::read_to_string(reports.join("watch.shepherds")).unwrap();
        assert_eq!(mark, "prs shepherd-new\n");
    }
}
