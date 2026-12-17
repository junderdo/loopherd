//! Who asked for a member: the person a member records as `started_by`, and
//! whom its prompt's `{requested_by}` names (D278 items 5 and 6).

use std::path::Path;

use crate::ledger::StartedBy;
use crate::serve::{Person, Role, Trust};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requester {
    /// The person's ID; `None` on a host that has never paired, which has no people yet.
    pub person: Option<String>,
    pub name: String,
    /// A linked GitHub login, which never identifies them.
    pub github: Option<String>,
}

impl Requester {
    /// The host's own person, whose CLI acts as the owner (D278 item 2): the
    /// first owner in `config_dir`'s `authority/devices.json`, else one named from `$USER`.
    pub fn host(config_dir: &Path) -> Requester {
        let people = Trust::at(config_dir.join("authority"))
            .people()
            .unwrap_or_default();
        people
            .into_iter()
            .map(|view| view.person)
            .find(|p| p.role == Role::Owner && p.removed_at.is_none())
            .map_or_else(
                || Requester {
                    person: None,
                    name: crate::serve::default_person_name(),
                    github: None,
                },
                |owner| Requester::of(&owner),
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
