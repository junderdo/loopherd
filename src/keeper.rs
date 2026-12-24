//! Each herd's keeper (D278 item 3): the one person whose shepherd acts on
//! the herd's loop and whose devices send its notifications.

use std::path::Path;

use anyhow::Result;

use crate::serve::{Person, Role, Trust, person_by_name_or_id};

/// The people on the authority this machine hosts, read to resolve keepers.
pub struct Roster {
    people: Vec<Person>,
}

/// Who keeps a herd, as seen from the host, whose own CLI is the owner person's (D278 item 2).
#[derive(Debug, PartialEq, Eq)]
pub enum Keeper {
    /// The owner person: the host's own shepherd acts.
    Here,
    /// Another person, by name: the host's shepherd watches but doesn't act.
    Elsewhere(String),
    /// A name or ID no one has; the host's shepherd acts until it's fixed.
    Unknown(String),
    /// A removed person, by name; the host's shepherd acts until it's fixed.
    Removed(String),
}

impl Roster {
    /// The people in `config_dir`'s `authority/devices.json`; none when the machine has never paired.
    pub fn read(config_dir: &Path) -> Result<Roster> {
        Roster::of(&Trust::at(config_dir.join("authority")))
    }

    /// The people `trust` holds.
    pub fn of(trust: &Trust) -> Result<Roster> {
        let people = trust
            .people()?
            .into_iter()
            .map(|view| view.person)
            .collect();
        Ok(Roster { people })
    }

    /// Whom a herd file's `keeper` names; `None` is the owner person, as is
    /// `$USER`'s name before the authority has made the owner from it.
    pub fn keeper(&self, setting: Option<&str>) -> Keeper {
        let Some(named) = setting else {
            return Keeper::Here;
        };
        let owner = self.owner();
        let is_default = || named.eq_ignore_ascii_case(&crate::serve::default_person_name());
        match person_by_name_or_id(&self.people, named) {
            Some(person) if person.removed_at.is_some() => Keeper::Removed(person.name.clone()),
            Some(person) if owner.is_some_and(|o| o.id == person.id) => Keeper::Here,
            Some(person) => Keeper::Elsewhere(person.name.clone()),
            None if owner.is_none() && is_default() => Keeper::Here,
            None => Keeper::Unknown(named.to_string()),
        }
    }

    /// The person whose shepherd acts on a herd whose file names `setting` as
    /// its `keeper`: the owner person while that names no one still here.
    pub fn acting_keeper(&self, setting: Option<&str>) -> Option<&Person> {
        match self.keeper(setting) {
            Keeper::Elsewhere(name) => self
                .people
                .iter()
                .find(|p| p.name == name && p.removed_at.is_none()),
            Keeper::Here | Keeper::Unknown(_) | Keeper::Removed(_) => self.owner(),
        }
    }

    /// How many people the authority has, removed ones left out; one before it has any.
    pub fn people(&self) -> usize {
        let present = self.people.iter().filter(|p| p.removed_at.is_none());
        present.count().max(1)
    }

    fn owner(&self) -> Option<&Person> {
        self.people
            .iter()
            .find(|p| p.role == Role::Owner && p.removed_at.is_none())
    }
}

impl Keeper {
    /// The keeper's name when someone other than the host's person keeps the herd.
    pub fn elsewhere(&self) -> Option<&str> {
        match self {
            Keeper::Elsewhere(name) => Some(name),
            _ => None,
        }
    }

    /// What `herds` says of a keeper the host's shepherd can't hand the herd to.
    pub fn problem(&self) -> Option<String> {
        match self {
            Keeper::Unknown(name) => Some(format!(
                "keeper {name} is no one on this authority; the owner's shepherd keeps it \
                 until the herd file names someone in `loopherd authority people`"
            )),
            Keeper::Removed(name) => Some(format!(
                "keeper {name} was removed; the owner's shepherd keeps it \
                 until the herd file names someone in `loopherd authority people`"
            )),
            Keeper::Here | Keeper::Elsewhere(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    struct Authority {
        dir: tempfile::TempDir,
        trust: Trust,
    }

    impl Authority {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let trust = Trust::at(dir.path().join("authority"));
            trust.adopt().unwrap();
            Authority { dir, trust }
        }

        fn add(&self, name: &str) -> Person {
            self.trust
                .issue(SystemTime::now(), Some(name))
                .unwrap()
                .person
        }

        fn roster(&self) -> Roster {
            Roster::read(self.dir.path()).unwrap()
        }

        fn owner(&self) -> Person {
            self.trust.issue(SystemTime::now(), None).unwrap().person
        }
    }

    #[test]
    fn a_herd_naming_no_keeper_is_kept_by_the_owner_person_here() {
        let authority = Authority::new();

        assert_eq!(authority.roster().keeper(None), Keeper::Here);
    }

    #[test]
    fn the_owner_person_by_name_or_id_keeps_here() {
        let authority = Authority::new();
        let owner = authority.owner();
        let roster = authority.roster();

        assert_eq!(roster.keeper(Some(&owner.name)), Keeper::Here);
        assert_eq!(roster.keeper(Some(&owner.id)), Keeper::Here);
    }

    #[test]
    fn another_person_by_name_or_id_keeps_elsewhere_by_name() {
        let authority = Authority::new();
        let bob = authority.add("bob");
        let roster = authority.roster();

        assert_eq!(roster.keeper(Some("bob")), Keeper::Elsewhere("bob".into()));
        assert_eq!(
            roster.keeper(Some(&bob.id)),
            Keeper::Elsewhere("bob".into())
        );
    }

    #[test]
    fn a_keeper_named_in_another_case_is_that_person() {
        let authority = Authority::new();
        authority.add("bob");
        let roster = authority.roster();

        assert_eq!(roster.keeper(Some("Bob")), Keeper::Elsewhere("bob".into()));
        let owner = authority.owner().name.to_ascii_uppercase();
        assert_eq!(roster.keeper(Some(&owner)), Keeper::Here);
    }

    #[test]
    fn a_name_no_one_has_is_unknown_and_a_removed_person_is_removed() {
        let authority = Authority::new();
        authority.add("carol");
        authority
            .trust
            .remove_person("carol", &[])
            .unwrap()
            .unwrap();
        let roster = authority.roster();

        assert_eq!(roster.keeper(Some("dave")), Keeper::Unknown("dave".into()));
        assert_eq!(
            roster.keeper(Some("carol")),
            Keeper::Removed("carol".into())
        );
        assert!(roster.keeper(Some("dave")).problem().is_some());
        assert!(roster.keeper(Some("carol")).problem().is_some());
        assert_eq!(roster.keeper(Some("dave")).elsewhere(), None);
    }

    #[test]
    fn a_machine_that_never_paired_has_one_person_who_keeps_every_herd() {
        let dir = tempfile::tempdir().unwrap();
        let roster = Roster::read(dir.path()).unwrap();

        assert_eq!(roster.people(), 1);
        assert_eq!(roster.keeper(None), Keeper::Here);
        let user = crate::serve::default_person_name();
        assert_eq!(roster.keeper(Some(&user)), Keeper::Here);
        assert_eq!(
            roster.keeper(Some("zed-other")),
            Keeper::Unknown("zed-other".into())
        );
    }

    #[test]
    fn people_counts_everyone_not_removed() {
        let authority = Authority::new();
        authority.add("bob");
        authority.add("carol");
        authority
            .trust
            .remove_person("carol", &[])
            .unwrap()
            .unwrap();

        assert_eq!(authority.roster().people(), 2);
    }
}
