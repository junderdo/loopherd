//! Which kind each herd on a machine paired with an authority is: private,
//! shared or followed (D508).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Serialize, Serializer};

use crate::addressed::OwnHerds;
use crate::authority::EmbeddedAuthority;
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
        Some(Kinds { url, place, hosted })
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

    /// `herd`'s, `None` while the authority can't say whether this machine,
    /// on the old `[authority] url`, publishes it.
    pub fn of(&self, herd: &str) -> Option<Tag> {
        if self.place.follows(herd) {
            let publisher = self.place.publisher(herd, &self.url);
            return Some(Tag::followed(&publisher, &self.url));
        }
        let shares = match &self.hosted {
            Some(own) => own.shares(herd).ok()?,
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
