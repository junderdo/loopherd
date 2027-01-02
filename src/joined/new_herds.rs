//! A waiting watch's look for herds first shared since it began (D563).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use super::{JoinedAuthority, Place};
use crate::herd_log::{HerdLog, Listing};
use crate::host_loop::requests;

/// How often a waiting watch asks the authority which herds it has.
pub const LOOK_EVERY: Duration = Duration::from_secs(10);

/// The herds the authority lists that a watch's [`JoinedAuthority`] hasn't read.
pub(super) struct NewHerds {
    listings: Receiver<Listing>,
    /// Ends the thread that asks for them once dropped.
    _asking: Sender<()>,
    self_hosted: bool,
    /// Those read whose first publish may still go on.
    arriving: BTreeSet<String>,
    /// Why each that can't be read can't, as last warned.
    unread: BTreeMap<String, String>,
}

impl NewHerds {
    /// Asks `log` every `every`, in a thread, as an authority that hangs takes
    /// half a minute to fail.
    pub fn look(log: Arc<dyn HerdLog>, every: Duration) -> Self {
        let (send, listings) = mpsc::channel();
        let (asking, ended) = mpsc::channel::<()>();
        thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(every) {
                // One that doesn't answer fails the watch's follows, which say so.
                if let Ok(listing) = log.listing()
                    && send.send(listing).is_err()
                {
                    return;
                }
            }
        });
        NewHerds {
            listings,
            _asking: asking,
            self_hosted: false,
            arriving: BTreeSet::new(),
            unread: BTreeMap::new(),
        }
    }

    /// Syncs the new herds `place` takes into `authority`, and returns those
    /// whose first publish is over. That sends each member's whole mailbox, and
    /// a watch that began partway through would tell its old reports as news.
    /// So a herd waits until a second read finds no more of it. While
    /// `config.toml` can't be read, which herds are followed can't be told.
    pub fn settled(
        &mut self,
        authority: &mut JoinedAuthority,
        place: &Place,
        warn: &mut dyn FnMut(&str),
    ) -> Vec<String> {
        if !place.follow_known {
            return vec![];
        }
        let mut new = self.arriving.clone();
        if let Some(listing) = self.listings.try_iter().last() {
            self.self_hosted = listing.self_hosted;
            let listed = listing.herds.into_iter();
            new.extend(listed.filter(|herd| !authority.states().contains_key(herd)));
        }
        new.retain(|herd| place.takes(herd));
        let mut settled = vec![];
        for herd in new {
            match authority.sync_one(&herd, self.self_hosted) {
                Ok(events) => {
                    self.unread.remove(&herd);
                    let arrives = events.iter().any(|e| requests::adopts(&e.write_id));
                    let read_before = !self.arriving.insert(herd.clone());
                    if read_before && !arrives {
                        self.arriving.remove(&herd);
                        settled.push(herd);
                    }
                }
                Err(e) => {
                    let why = format!(
                        "warning: {herd} is new on the authority and goes unwatched until it can \
                         be read: {e:#}"
                    );
                    if self.unread.get(&herd) != Some(&why) {
                        warn(&why);
                        self.unread.insert(herd, why);
                    }
                }
            }
        }
        settled
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::herd_log::InProcessLog;
    use crate::herd_state;

    /// A laptop joined to `log`, whose watch hears the listings it is told.
    struct Laptop {
        log: Arc<InProcessLog>,
        dir: TempDir,
        joined: JoinedAuthority,
        new: NewHerds,
        listings: Sender<Listing>,
        warned: Vec<String>,
    }

    impl Laptop {
        fn new() -> Self {
            let log = Arc::new(InProcessLog::new(herd_state::fold));
            let dir = TempDir::new().unwrap();
            let (listings, heard) = mpsc::channel();
            let new = NewHerds {
                listings: heard,
                _asking: mpsc::channel().0,
                self_hosted: false,
                arriving: BTreeSet::new(),
                unread: BTreeMap::new(),
            };
            Laptop {
                joined: JoinedAuthority::new(log.clone(), dir.path(), &[7; 32]),
                log,
                dir,
                new,
                listings,
                warned: vec![],
            }
        }

        fn publish(&self, herd: &str, write_id: &str, body: Value) {
            self.log.append(herd, write_id, body).unwrap();
        }

        fn list(&self) {
            self.listings.send(self.log.listing().unwrap()).unwrap();
        }

        /// The herds settled, by `config.toml` holding `config`.
        fn settled(&mut self, config: &str) -> Vec<String> {
            fs::write(self.dir.path().join("config.toml"), config).unwrap();
            let place = self.joined.place().clone().configured(self.dir.path());
            let warned = &mut self.warned;
            self.new.settled(&mut self.joined, &place, &mut |why| {
                warned.push(why.to_string());
            })
        }
    }

    fn defined() -> Value {
        json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}})
    }

    fn blocked(member: &str) -> Value {
        json!({"kind": "pane.state", "member": member, "state": "blocked"})
    }

    #[test]
    fn a_herd_settles_once_a_read_finds_no_more_of_its_first_publish() {
        let mut laptop = Laptop::new();
        laptop.publish("beta", "desk-adopt-1", defined());
        laptop.list();
        assert!(laptop.settled("").is_empty());

        laptop.publish("beta", "desk-adopt-2", blocked("b-1"));
        assert!(laptop.settled("").is_empty());

        // However busy it is from then on.
        laptop.publish("beta", "desk-sync-3", blocked("b-2"));
        assert_eq!(laptop.settled(""), ["beta"]);
        assert_eq!(laptop.joined.states()["beta"].cursor, 3);

        laptop.list();
        assert!(laptop.settled("").is_empty());
        assert!(laptop.warned.is_empty(), "{:?}", laptop.warned);
    }

    #[test]
    fn no_herd_is_read_while_config_toml_cant_say_if_its_followed() {
        let mut laptop = Laptop::new();
        laptop.publish("beta", "desk-adopt-1", defined());
        laptop.publish("gamma", "desk-adopt-1", defined());
        laptop.list();
        for broken in [0, 1] {
            assert!(laptop.settled("follow = [\"gamma\"\n").is_empty());
            assert!(laptop.joined.states().is_empty(), "{broken}");
        }

        assert!(laptop.settled("follow = [\"gamma\"]\n").is_empty());
        assert_eq!(laptop.settled("follow = [\"gamma\"]\n"), ["gamma"]);
        assert!(!laptop.joined.states().contains_key("beta"));

        // Followed while the watch waits.
        laptop.list();
        assert!(laptop.settled("").is_empty());
        assert_eq!(laptop.settled(""), ["beta"]);
    }

    #[test]
    fn a_herd_that_cant_be_read_is_warned_of_once_and_holds_up_no_other() {
        let mut laptop = Laptop::new();
        laptop.publish("beta", "desk-adopt-1", defined());
        let unreadable = json!({"kind": "ledger.member_set", "member": "b-1", "record": 7});
        laptop.publish("beta", "desk-adopt-2", unreadable);
        laptop.publish("gamma", "desk-adopt-1", defined());

        laptop.list();
        assert!(laptop.settled("").is_empty());
        assert_eq!(laptop.settled(""), ["gamma"]);
        laptop.list();
        assert!(laptop.settled("").is_empty());

        assert_eq!(laptop.warned.len(), 1, "{:?}", laptop.warned);
        assert!(
            laptop.warned[0].contains("beta is new on the authority"),
            "{:?}",
            laptop.warned
        );
    }
}
