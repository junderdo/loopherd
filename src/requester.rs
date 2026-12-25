//! Who asked for a member: the person a member records as `started_by`, and
//! whom its prompt's `{requested_by}` names (D278 items 5 and 6).

use std::path::Path;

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
        let roster = Roster::read(config_dir).ok();
        let own = roster.as_ref().and_then(Roster::own);
        own.map_or_else(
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
