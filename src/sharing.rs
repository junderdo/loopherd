//! Which kind each herd on a machine paired with an authority is: private,
//! shared or followed (D508).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Serialize, Serializer};

use crate::addressed::OwnHerds;
use crate::authority::EmbeddedAuthority;
use crate::away::Unreached;
use crate::config::AuthoritySetting;
use crate::herd::{Paths, Shepherded};
use crate::joined::Place;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Private,
    Shared,
    /// Published by the device named.
    Followed(String),
}

/// A herd's kind, and the URL of the authority a shared or followed one is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub kind: Kind,
    authority: Option<String>,
}

impl Tag {
    pub fn followed(device: &str, authority: &str) -> Tag {
        Tag {
            kind: Kind::Followed(device.into()),
            authority: Some(authority.into()),
        }
    }

    pub fn is_followed(&self) -> bool {
        matches!(self.kind, Kind::Followed(_))
    }

    pub fn text(&self) -> String {
        match &self.kind {
            Kind::Private => "private".into(),
            Kind::Shared => "shared".into(),
            Kind::Followed(device) => format!("followed from {device}"),
        }
    }
}

/// As `sharing`, with `followed_from` and `authority` where the herd has them.
impl Serialize for Tag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Fields<'a> {
            sharing: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            followed_from: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            authority: Option<&'a str>,
        }
        let (sharing, followed_from) = match &self.kind {
            Kind::Private => ("private", None),
            Kind::Shared => ("shared", None),
            Kind::Followed(device) => ("followed", Some(device.as_str())),
        };
        let authority = self.authority.as_deref();
        Fields {
            sharing,
            followed_from,
            authority,
        }
        .serialize(serializer)
    }
}

/// What tells the kind of each herd this machine lists.
pub struct Kinds {
    url: String,
    place: Place,
    /// On the old `[authority] url`, what asks that authority which it shares.
    hosted: Option<Arc<OwnHerds>>,
    untold: Mutex<Untold>,
}

/// The herds whose kind that authority couldn't tell.
#[derive(Default)]
struct Untold {
    herds: BTreeSet<String>,
    why: String,
    /// It can't be reached, so no other herd is asked about: each could take as long to fail.
    unreached: bool,
}

impl Kinds {
    /// `None` on a machine that publishes to and follows no authority, and
    /// while its `config.toml`, which says what it shares, can't be read.
    pub fn read(config: &Path, state: &Path) -> Option<Kinds> {
        let (url, hosts) = match crate::config::read(&config.join("config.toml"))
            .ok()?
            .authority?
        {
            AuthoritySetting::Joined(url) => (url, false),
            AuthoritySetting::Hosts(url) => (url, true),
            AuthoritySetting::Embedded | AuthoritySetting::Serves(_) => return None,
        };
        let key = crate::serve::pairing_key(config).ok();
        let hosted = hosts.then(|| {
            let label = crate::serve::host_label(Some(config)).unwrap_or_default();
            Arc::new(OwnHerds::new(config.into(), state.into(), label))
        });
        let place = Place::of(state, config, key.as_ref());
        let place = match hosts {
            true => place.hosting(Default::default()),
            false => place,
        };
        Some(Kinds {
            url,
            place,
            hosted,
            untold: Mutex::default(),
        })
    }

    /// The shepherd over each herd this machine follows, by [`Place::shepherds`].
    pub fn followed_shepherds(&self) -> BTreeMap<String, String> {
        self.place.shepherds()
    }

    pub fn from_env() -> Option<Kinds> {
        Kinds::read_for(&EmbeddedAuthority::from_env().ok()?)
    }

    /// [`Kinds::read`] from the dirs `authority` keeps its stores in.
    pub fn read_for(authority: &EmbeddedAuthority) -> Option<Kinds> {
        let local = authority.local_paths();
        Kinds::read(local.config?, local.state)
    }

    /// Each herd this machine follows, with the shepherd over it here.
    pub fn followed_herds(&self, paths: &Paths) -> Vec<Shepherded> {
        let shepherds = self.place.shepherds().into_iter();
        let followed = shepherds.filter_map(|(herd, shepherd)| {
            let text = self.place.definition(&herd)?;
            crate::herd::followed(paths, &herd, &text, shepherd)
        });
        followed.collect()
    }

    /// Whether `own`'s authority says this machine publishes `herd`, noting one it can't tell.
    fn shared_on(&self, own: &OwnHerds, herd: &str) -> Option<bool> {
        let mut untold = self.untold.lock().unwrap();
        if !untold.unreached {
            match own.shares(herd) {
                Ok(shared) => return Some(shared),
                Err(e) => {
                    untold.unreached = e.is::<Unreached>();
                    untold.why = format!("{e:#}");
                }
            }
        }
        untold.herds.insert(herd.into());
        None
    }

    /// The herds [`Kinds::of`] couldn't tell the kind of, and why, as one warning.
    pub fn problem(&self) -> Option<String> {
        let untold = self.untold.lock().unwrap();
        let herds: Vec<&str> = untold.herds.iter().map(String::as_str).collect();
        (!herds.is_empty()).then(|| {
            format!(
                "warning: can't tell whether this machine shares {}: {}",
                herds.join(", "),
                untold.why
            )
        })
    }

    /// `herd`'s, `None` while the authority can't say whether this machine,
    /// on the old `[authority] url`, publishes it.
    pub fn of(&self, herd: &str) -> Option<Tag> {
        if self.place.follows(herd) {
            let publisher = self.place.publisher(herd, &self.url);
            return Some(Tag::followed(&publisher, &self.url));
        }
        let shares = match &self.hosted {
            Some(own) => self.shared_on(own, herd)?,
            None => self.place.shares(herd),
        };
        Some(match shares {
            true => Tag {
                kind: Kind::Shared,
                authority: Some(self.url.clone()),
            },
            false => Tag {
                kind: Kind::Private,
                authority: None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[test]
    fn on_the_old_form_an_unreachable_authority_is_asked_once_a_listing_and_the_herds_named() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        std::thread::spawn(move || {
            for tcp in listener.incoming() {
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = tcp.unwrap().read(&mut [0; 1]);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("authority")).unwrap();
        let pairing = serde_json::json!({
            "url": url, "device": "desk", "token": "t", "pin": "00".repeat(32),
        });
        let client = dir.path().join("authority/client.json");
        std::fs::write(client, pairing.to_string()).unwrap();
        let old_form = format!("[authority]\nurl = \"{url}\"\n");
        std::fs::write(dir.path().join("config.toml"), old_form).unwrap();
        let kinds = Kinds::read(dir.path(), dir.path()).unwrap();
        assert_eq!(kinds.problem(), None);

        assert_eq!(kinds.of("alpha"), None);
        let once = asked.load(Ordering::SeqCst);
        // Past how long `OwnHerds` keeps a failure, as after each slow one.
        std::thread::sleep(Duration::from_millis(5200));
        assert_eq!(kinds.of("beta"), None);

        assert!(once > 0);
        assert_eq!(asked.load(Ordering::SeqCst), once);
        let problem = kinds.problem().unwrap();
        let said = "warning: can't tell whether this machine shares alpha, beta: ";
        assert!(problem.starts_with(said), "{problem}");
    }
}
