//! A waiting watch's look for herds first shared since it began (D563).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use super::{Handover, JoinedAuthority, Place, is_gone};
use crate::herd_log::{HerdLog, Listing};
use crate::host_loop::requests;

/// How often a waiting watch asks the authority which herds it has.
pub const LOOK_EVERY: Duration = Duration::from_secs(10);

/// The herds the authority lists that a watch hasn't read.
pub(super) struct NewHerds {
    listings: Receiver<Listing>,
    /// Ends the thread that asks for them once dropped.
    _asking: Sender<()>,
    /// Those read whose first publish may still go on. A watch begun anew
    /// reads them afresh: another command may have moved their stored cursor
    /// past what would tell.
    arriving: BTreeSet<String>,
}

impl NewHerds {
    /// Asks `log` now and then every `every`, in a thread, as an authority
    /// that hangs takes half a minute to fail.
    pub fn look(log: Arc<dyn HerdLog>, every: Duration) -> Self {
        let (send, listings) = mpsc::channel();
        let (asking, ended) = mpsc::channel::<()>();
        thread::spawn(move || {
            loop {
                // One that doesn't answer fails the watch's follows, which say so.
                if let Ok(listing) = log.listing()
                    && send.send(listing).is_err()
                {
                    return;
                }
                let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(every) else {
                    return;
                };
            }
        });
        NewHerds {
            listings,
            _asking: asking,
            arriving: BTreeSet::new(),
        }
    }

    /// Syncs the herds `place` takes that the watch hasn't read, by
    /// `handover`, into `authority`, and returns those whose first publish is
    /// over, as read from now on. That sends each member's whole mailbox, and a
    /// watch that began partway through would tell its old reports as news. So
    /// a herd waits until a second read finds no more of it. While
    /// `config.toml` can't be read, which herds are followed can't be told.
    pub fn settled(
        &mut self,
        authority: &mut JoinedAuthority,
        place: &Place,
        handover: &mut Handover,
        warn: &mut dyn FnMut(&str),
    ) -> Vec<String> {
        let Some(read) = handover.read.as_ref().filter(|_| place.follow_known) else {
            return vec![];
        };
        let mut new = self.arriving.clone();
        if let Some(Listing { herds, .. }) = self.listings.try_iter().last() {
            self.arriving.retain(|herd| herds.contains(herd));
            handover.told.retain(|herd, _| herds.contains(herd));
            new = herds.into_iter().filter(|h| !read.contains(h)).collect();
        }
        new.retain(|herd| place.takes(herd));
        let mut settled = vec![];
        for herd in new {
            match authority.sync_one(&herd) {
                Ok(events) => {
                    handover.told.remove(&herd);
                    let arrives = events.iter().any(|e| requests::adopts(&e.write_id));
                    let read_before = !self.arriving.insert(herd.clone());
                    if read_before && !arrives {
                        self.arriving.remove(&herd);
                        handover.read.get_or_insert_default().insert(herd.clone());
                        settled.push(herd);
                    }
                }
                // Unshared since it was listed.
                Err(e) if is_gone(&e) => {
                    self.arriving.remove(&herd);
                }
                Err(e) => {
                    let why = format!(
                        "warning: {herd} is new on the authority and goes unwatched until it can \
                         be read: {e:#}"
                    );
                    if let Some(why) = handover.untold(&herd, why) {
                        warn(&why);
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
        handover: Handover,
        warned: Vec<String>,
    }

    impl Laptop {
        fn new() -> Self {
            let log = Arc::new(InProcessLog::new(herd_state::fold));
            let dir = TempDir::new().unwrap();
            let (new, listings) = told();
            Laptop {
                joined: JoinedAuthority::new(log.clone(), dir.path(), &[7; 32]),
                log,
                dir,
                new,
                listings,
                handover: Handover {
                    read: Some(BTreeSet::new()),
                    ..Handover::default()
                },
                warned: vec![],
            }
        }

        /// As a watch begun in this one's place has it.
        fn begin_anew(&mut self) {
            (self.new, self.listings) = told();
            self.joined = JoinedAuthority::new(self.log.clone(), self.dir.path(), &[7; 32]);
        }

        fn publish(&self, herd: &str, write_id: &str, body: Value) {
            self.log.append(herd, write_id, body).unwrap();
        }

        fn list(&self) {
            self.listings.send(self.log.listing().unwrap()).unwrap();
        }

        fn list_only(&self, herds: &[&str]) {
            let herds = herds.iter().map(|herd| herd.to_string()).collect();
            let listing = self.log.listing().unwrap();
            self.listings.send(Listing { herds, ..listing }).unwrap();
        }

        /// The herds settled, by `config.toml` holding `config`.
        fn settled(&mut self, config: &str) -> Vec<String> {
            fs::write(self.dir.path().join("config.toml"), config).unwrap();
            let place = self.joined.place().clone().configured(self.dir.path());
            let warned = &mut self.warned;
            let handover = &mut self.handover;
            (self.new).settled(&mut self.joined, &place, handover, &mut |why| {
                warned.push(why.to_string());
            })
        }
    }

    /// New herds by the listings sent.
    fn told() -> (NewHerds, Sender<Listing>) {
        let (listings, heard) = mpsc::channel();
        let new = NewHerds {
            listings: heard,
            _asking: mpsc::channel().0,
            arriving: BTreeSet::new(),
        };
        (new, listings)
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
    fn a_herd_a_host_publishes_over_several_passes_settles_once_all_of_it_is_up() {
        use crate::authority::{Authority, EmbeddedAuthority};
        use crate::host_loop::mirror::Mirror;
        use crate::host_loop::requests::Writer;
        use crate::report::{Body, Entry};

        let mut laptop = Laptop::new();
        let desk = TempDir::new().unwrap();
        let mut stores = EmbeddedAuthority::at(desk.path());
        let created = (stores.herds()).create("beta", "repo = \"/r\"\n", &[], &|| Ok(()));
        created.unwrap();
        let record = json!({
            "name": "b-1", "pane_id": "w1:p1", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T09:00:00Z", "herd": "beta",
        });
        let record = serde_json::from_value(record).unwrap();
        stores.ledger_mut().record(record).unwrap();
        for n in 0..70 {
            let text = format!("old {n}");
            let entry = Entry::new(std::time::SystemTime::now(), Body::Done { text });
            stores.mailboxes().append("b-1", &entry).unwrap();
        }
        let config = "authority = \"https://cloud.example:443\"\n[shared]\nbeta = true\n";
        fs::write(desk.path().join("config.toml"), config).unwrap();
        let log = laptop.log.clone();
        let host = Mirror::new(&stores, &*log, desk.path(), Writer::Device("desk".into()));
        let host = host.sharing(Some(crate::share::Sharing {
            config_dir: desk.path().into(),
            state: desk.path().into(),
            url: "https://cloud.example:443".into(),
            key: [0; 32],
            device: "desk".into(),
            hosted: None,
            serving: None,
        }));

        // The watch looks after each pass.
        let mut heads = vec![];
        loop {
            assert_eq!(host.pass(None).failed, Vec::<String>::new());
            let head = log.snapshot("beta").unwrap().cursor;
            if heads.last() == Some(&head) {
                break;
            }
            heads.push(head);
            laptop.list();
            assert!(laptop.settled("").is_empty(), "{heads:?}");
        }

        assert_eq!(heads, [20, 40, 60, 72]);
        assert_eq!(laptop.settled(""), ["beta"]);
        assert_eq!(laptop.joined.states()["beta"].cursor, 72);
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
        laptop.begin_anew();
        laptop.list();
        assert!(laptop.settled("").is_empty());

        assert_eq!(laptop.warned.len(), 1, "{:?}", laptop.warned);
        assert!(
            laptop.warned[0].contains("beta is new on the authority"),
            "{:?}",
            laptop.warned
        );
    }

    #[test]
    fn a_watch_begun_anew_reads_a_herd_twice_itself_before_it_settles() {
        let mut laptop = Laptop::new();
        laptop.publish("beta", "desk-adopt-1", defined());
        laptop.list();
        assert!(laptop.settled("").is_empty());

        laptop.publish("beta", "desk-adopt-2", blocked("b-1"));
        // As `loopherd host` here does every second.
        let mut host = JoinedAuthority::new(laptop.log.clone(), laptop.dir.path(), &[7; 32]);
        host.sync().unwrap();
        laptop.begin_anew();
        laptop.list();
        assert!(laptop.settled("").is_empty());
        assert_eq!(laptop.settled(""), ["beta"]);
    }

    #[test]
    fn a_herd_unshared_while_it_arrives_is_let_go_of_unsaid() {
        let mut laptop = Laptop::new();
        laptop.publish("beta", "desk-adopt-1", defined());
        laptop.list();
        assert!(laptop.settled("").is_empty());
        laptop.list_only(&[]);
        assert!(laptop.settled("").is_empty());
        assert!(laptop.settled("").is_empty());

        // Gone between the list and the read.
        laptop.list_only(&["gamma"]);
        assert!(laptop.settled("").is_empty());

        assert!(laptop.warned.is_empty(), "{:?}", laptop.warned);
        assert!(laptop.new.arriving.is_empty());
    }
}
