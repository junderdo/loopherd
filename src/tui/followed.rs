//! The herds this machine follows, which the view shows and never acts on (D508).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::mail::Mail;
use crate::herd_view::{Herd, Member, Options};
use crate::status::Read;

/// How long after a read of the followed herds the next begins.
const EVERY: Duration = Duration::from_secs(5);

/// One read of the followed herds, retired members and all.
#[derive(Clone, Default)]
pub struct Snapshot {
    pub herds: Vec<Herd>,
    pub retired: Vec<Member>,
    pub mail: Mail,
    /// The shepherd over each herd here.
    pub shepherds: BTreeMap<String, String>,
    /// Why the herds aren't as they are now, for the view's notes.
    pub problem: Option<String>,
}

/// The last [`Snapshot`], which a thread of its own keeps reading, as the
/// authority may take long to answer or not answer at all.
#[derive(Clone, Default)]
pub struct Followed(Arc<Latest>);

#[derive(Default)]
struct Latest {
    snapshot: Mutex<Snapshot>,
    unshown: AtomicBool,
}

impl Followed {
    /// Keeps reading with `read`, given the snapshot before.
    pub fn reading(read: impl Fn(Snapshot) -> Snapshot + Send + 'static) -> Followed {
        let followed = Followed::default();
        let latest = Arc::downgrade(&followed.0);
        std::thread::spawn(move || {
            let mut last = Snapshot::default();
            loop {
                let next = read(last);
                let Some(latest) = latest.upgrade() else {
                    return;
                };
                last = next.clone();
                *latest.snapshot.lock().unwrap() = next;
                latest.unshown.store(true, Ordering::Relaxed);
                drop(latest);
                std::thread::sleep(EVERY);
            }
        });
        followed
    }

    #[cfg(test)]
    pub fn showing(snapshot: Snapshot) -> Followed {
        Followed(Arc::new(Latest {
            snapshot: Mutex::new(snapshot),
            unshown: AtomicBool::new(true),
        }))
    }

    /// Whether a read came in since this was last asked.
    pub fn take_unshown(&self) -> bool {
        self.0.unshown.swap(false, Ordering::Relaxed)
    }

    pub fn shepherds(&self) -> BTreeMap<String, String> {
        self.0.snapshot.lock().unwrap().shepherds.clone()
    }

    /// Adds the followed herds to `read` and `mail`, of this machine's own.
    pub fn add_to(&self, read: &mut Read, mail: &mut Mail, options: Options) {
        let Snapshot {
            mut herds,
            mut retired,
            mail: theirs,
            problem,
            ..
        } = self.0.snapshot.lock().unwrap().clone();
        let members = herds.iter_mut().flat_map(|h| &mut h.members);
        members.chain(&mut retired).for_each(|m| m.followed = true);
        let view = &mut read.view;
        let shown = |h: &Herd| options.all || !h.members.is_empty() || h.paused.is_some();
        view.herds.extend(herds.into_iter().filter(shown));
        view.herds.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(own) = &mut view.retired {
            own.extend(retired);
        }
        mail.add_followed(theirs);
        if let Some(problem) = problem {
            let own = read.problem.take().map(|own| own + "\n");
            read.problem = Some(own.unwrap_or_default() + &problem);
        }
    }
}
