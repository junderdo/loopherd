//! Who asked for a member: the person a member records as `started_by`, and
//! whom its prompt's `{requested_by}` names (D278 items 5 and 6).

use std::path::Path;
use std::sync::{Arc, LazyLock};

use crate::keeper::Roster;
use crate::ledger::StartedBy;
use crate::serve::Person;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requester {
    /// The person's ID; `None` on a host that has never paired, which has no people yet.
    pub person: Option<String>,
    pub name: String,
    /// A linked GitHub login, which never identifies them.
    pub github: Option<String>,
}

impl Requester {
    /// The host's own person (D278 item 2), as [`Roster::own`] finds them in
    /// `config_dir`'s authority's people, else one named from `$USER`.
    pub fn host(config_dir: &Path) -> Requester {
        Requester::own(Roster::read(config_dir).ok().as_ref())
    }

    /// The person whose ID is `id`, who sent a request through the remote authority
    /// `config_dir`'s herds are on. One its list doesn't hold goes under the host's own
    /// person's name, but as no person of the host's.
    pub fn through_remote(config_dir: &Path, id: Option<&str>) -> Requester {
        let remote = Roster::remote(config_dir);
        if let Some(sender) = id.and_then(|id| remote.as_ref()?.person(id)) {
            return Requester::of(sender);
        }
        // Not `Roster::read`, which would ask the authority again.
        let roster = remote.or_else(|| Roster::local(config_dir).ok());
        Requester {
            person: None,
            ..Requester::own(roster.as_ref())
        }
    }

    fn own(roster: Option<&Roster>) -> Requester {
        roster.and_then(Roster::own).map_or_else(
            || Requester {
                person: None,
                name: crate::serve::default_person_name(),
                github: None,
            },
            Requester::of,
        )
    }

    pub fn of(person: &Person) -> Requester {
        Requester {
            person: Some(person.id.clone()),
            name: person.name.clone(),
            github: person.github.clone(),
        }
    }

    /// What the member records as `started_by`; nothing before the host has people.
    pub fn started_by(&self) -> Option<StartedBy> {
        Some(StartedBy {
            person: self.person.clone()?,
            name: self.name.clone(),
        })
    }

    /// What `{requested_by}` fills in: the name, then `(@login)` when one is linked.
    pub fn placeholder(&self) -> String {
        match &self.github {
            Some(login) => format!("{} (@{login})", self.name),
            None => self.name.clone(),
        }
    }
}

/// A [`Requester`] looked up when first asked for, then kept by every clone. The lookup may
/// wait on a remote authority, so a command makes it at most once, and only if it names them.
#[derive(Clone)]
pub struct Asker(Arc<LazyLock<Requester, Lookup>>);

type Lookup = Box<dyn FnOnce() -> Requester + Send>;

impl Asker {
    pub fn lazily(lookup: impl FnOnce() -> Requester + Send + 'static) -> Asker {
        Asker(Arc::new(LazyLock::new(Box::new(lookup))))
    }

    /// The host's own person, as [`Requester::host`] finds them.
    pub fn host(config_dir: &Path) -> Asker {
        let config_dir = config_dir.to_path_buf();
        Asker::lazily(move || Requester::host(&config_dir))
    }

    pub fn get(&self) -> &Requester {
        &self.0
    }
}

impl From<Requester> for Asker {
    fn from(requester: Requester) -> Asker {
        Asker::lazily(move || requester)
    }
}
