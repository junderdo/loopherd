//! Each herd's keeper (D278 item 3): the one person whose shepherd acts on
//! the herd's loop and whose devices send its notifications.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;

use crate::serve::{Person, RemotePeople, Role, Trust, hosted_people, person_by_name_or_id};

/// The people of the authority this machine's herds are on, read to resolve keepers and requesters.
pub struct Roster {
    people: Vec<Person>,
    /// The ID of the person this machine acts as, where a remote authority said.
    own: Option<String>,
}

/// Who keeps a herd, as seen from the host, whose own CLI is its own person's (D278 item 2).
#[derive(Debug, PartialEq, Eq)]
pub enum Keeper {
    /// The host's own person: the host's own shepherd acts.
    Here,
    /// Another person, by name: the host's shepherd watches but doesn't act.
    Elsewhere(String),
    /// A name or ID no one has; the host's shepherd acts until it's fixed.
    Unknown(String),
    /// A removed person, by name; the host's shepherd acts until it's fixed.
    Removed(String),
}

/// Whose shepherd acts on a herd's loop, as seen from a machine that follows the herd (D508 item 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acts {
    /// This machine's.
    Here,
    /// This person's, by name, on a machine not known here.
    Keeper(String),
    /// The machine's that publishes the herd.
    Publisher,
}

/// What a machine that follows herds tells who acts on each by.
pub struct Following<'a> {
    /// The authority's people, `None` when they can't be told.
    pub roster: Option<&'a Roster>,
    /// The herds that a machine of this one's person publishes, `None` from
    /// an authority that doesn't say.
    pub published_by_you: Option<BTreeSet<String>>,
}

impl Following<'_> {
    /// Who acts on `herd`, whose file names `setting` as its `keeper`. A
    /// machine acts only on what the authority said, never on a guess, or
    /// two would.
    pub fn acts(&self, herd: &str, setting: Option<&str>) -> Acts {
        let Some(named) = setting else {
            return Acts::Publisher;
        };
        let Some(roster) = self.roster else {
            return Acts::Keeper(named.to_string());
        };
        let person = person_by_name_or_id(&roster.people, named);
        // Its publisher keeps a herd whose keeper is no one on the authority.
        let Some(person) = person.filter(|person| person.removed_at.is_none()) else {
            return Acts::Publisher;
        };
        let published = self.published_by_you.as_ref().map(|by| by.contains(herd));
        match (roster.own.as_ref() == Some(&person.id), published) {
            (true, Some(false)) => Acts::Here,
            (true, Some(true)) => Acts::Publisher,
            _ => Acts::Keeper(person.name.clone()),
        }
    }

    /// Whether this machine's person keeps `herd`, whose file names `setting`
    /// as its `keeper`; `None` when the authority didn't say enough to tell.
    pub fn keeps(&self, herd: &str, setting: Option<&str>) -> Option<bool> {
        if let Some(named) = setting {
            let roster = self.roster?;
            let person = person_by_name_or_id(&roster.people, named);
            if let Some(person) = person.filter(|person| person.removed_at.is_none()) {
                return Some(*roster.own.as_ref()? == person.id);
            }
        }
        Some(self.published_by_you.as_ref()?.contains(herd))
    }
}

impl Roster {
    /// [`crate::test_fakes::cloud_people`], as `own`'s device is told of them.
    #[cfg(test)]
    pub fn of_cloud_people(own: Option<&str>) -> Roster {
        Roster {
            people: serde_json::from_value(crate::test_fakes::cloud_people()).unwrap(),
            own: own.map(str::to_string),
        }
    }

    /// `people`, as the authority tells the device of the one whose ID is `own`.
    #[cfg(test)]
    pub fn told(people: serde_json::Value, own: &str) -> Roster {
        Roster {
            people: serde_json::from_value(people).unwrap(),
            own: Some(own.to_string()),
        }
    }

    /// The people of the authority `pairing` is with, asked for now.
    pub fn asked(pairing: &crate::serve::Joined) -> Result<Roster> {
        let RemotePeople { people, you, .. } = crate::serve::people_now(pairing)?;
        Ok(Roster { people, own: you })
    }

    /// The people of the authority at `url`, which `config_dir`'s machine follows herds on.
    pub fn followed(config_dir: &Path, url: &str) -> Result<Roster> {
        let RemotePeople { people, you, .. } = crate::serve::people_of(config_dir, url)?;
        Ok(Roster { people, own: you })
    }

    /// The people of the remote authority `config_dir` hosts its herds on (D496); else those in
    /// its own `authority/devices.json`, none when the machine has never paired.
    pub fn read(config_dir: &Path) -> Result<Roster> {
        match Roster::remote(config_dir) {
            Some(roster) => Ok(roster),
            None => Roster::local(config_dir),
        }
    }

    /// As [`Roster::read`], with the people of the authority `config_dir` joined
    /// even while it shares no herd there, if they are known.
    pub fn joined(config_dir: &Path) -> Result<Roster> {
        let joined = crate::config::joined_authority(&config_dir.join("config.toml"));
        let people =
            (joined.ok().flatten()).and_then(|url| crate::serve::people_of(config_dir, &url).ok());
        match people {
            Some(RemotePeople { people, you, .. }) => Ok(Roster { people, own: you }),
            None => Roster::read(config_dir),
        }
    }

    /// The people in `config_dir`'s own `authority/devices.json`.
    pub fn local(config_dir: &Path) -> Result<Roster> {
        Roster::of(&Trust::at(config_dir.join("authority")))
    }

    /// The people of the remote authority `config_dir` hosts its herds on, if it hosts them on
    /// one whose people are known.
    pub fn remote(config_dir: &Path) -> Option<Roster> {
        Roster::hosted(config_dir).ok()
    }

    /// As [`Roster::remote`], failing with why those people aren't known.
    pub fn hosted(config_dir: &Path) -> Result<Roster> {
        let RemotePeople { people, you, .. } = hosted_people(config_dir)?;
        Ok(Roster { people, own: you })
    }

    /// The people `trust` holds.
    pub fn of(trust: &Trust) -> Result<Roster> {
        let people = trust
            .people()?
            .into_iter()
            .map(|view| view.person)
            .collect();
        Ok(Roster { people, own: None })
    }

    /// Whom a herd file's `keeper` names; `None` is the host's own person, as is
    /// `$USER`'s name before the authority has made the owner from it.
    pub fn keeper(&self, setting: Option<&str>) -> Keeper {
        let Some(named) = setting else {
            return Keeper::Here;
        };
        let own = self.own();
        let is_default = || named.eq_ignore_ascii_case(&crate::serve::default_person_name());
        match person_by_name_or_id(&self.people, named) {
            Some(person) if person.removed_at.is_some() => Keeper::Removed(person.name.clone()),
            Some(person) if own.is_some_and(|o| o.id == person.id) => Keeper::Here,
            Some(person) => Keeper::Elsewhere(person.name.clone()),
            None if own.is_none() && is_default() => Keeper::Here,
            None => Keeper::Unknown(named.to_string()),
        }
    }

    /// The person whose shepherd acts on a herd whose file names `setting` as
    /// its `keeper`: the host's own person while that names no one still here.
    pub fn acting_keeper(&self, setting: Option<&str>) -> Option<&Person> {
        match self.keeper(setting) {
            Keeper::Elsewhere(name) => self
                .people
                .iter()
                .find(|p| p.name == name && p.removed_at.is_none()),
            Keeper::Here | Keeper::Unknown(_) | Keeper::Removed(_) => self.own(),
        }
    }

    /// How many people the authority has, removed ones left out; one before it has any.
    pub fn people(&self) -> usize {
        let present = self.people.iter().filter(|p| p.removed_at.is_none());
        present.count().max(1)
    }

    /// The person whose ID is `id`, removed or not.
    pub fn person(&self, id: &str) -> Option<&Person> {
        self.people.iter().find(|p| p.id == id)
    }

    /// The person the host's own commands act as: the one a remote authority says its device
    /// belongs to, else the owner person, the first owner not removed (D278 item 2).
    pub fn own(&self) -> Option<&Person> {
        let said = self.own.as_deref().and_then(|id| self.person(id));
        said.or_else(|| {
            self.people
                .iter()
                .find(|p| p.role == Role::Owner && p.removed_at.is_none())
        })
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

    use serde_json::json;

    use super::*;
    use crate::test_fakes::{RemoteAuthority, cloud_people};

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

    /// A machine hosting its herds on a remote authority as `own`'s device, and that authority.
    fn hosting_as(own: &str) -> (tempfile::TempDir, RemoteAuthority) {
        let dir = tempfile::tempdir().unwrap();
        let remote = RemoteAuthority::hosting(dir.path(), cloud_people(), own);
        (dir, remote)
    }

    fn keeper(dir: &tempfile::TempDir, named: &str) -> Keeper {
        Roster::read(dir.path()).unwrap().keeper(Some(named))
    }

    #[test]
    fn a_host_on_a_remote_authority_resolves_keepers_from_that_authoritys_people() {
        let (dir, _remote) = hosting_as("p-alice");

        assert_eq!(keeper(&dir, "bob"), Keeper::Elsewhere("bob".into()));
        assert_eq!(keeper(&dir, "p-bob"), Keeper::Elsewhere("bob".into()));
        assert_eq!(keeper(&dir, "carol"), Keeper::Removed("carol".into()));
        assert_eq!(keeper(&dir, "zed"), Keeper::Unknown("zed".into()));
        assert_eq!(Roster::read(dir.path()).unwrap().people(), 3);
    }

    #[test]
    fn on_a_remote_authority_the_person_whose_device_hosts_keeps_here_not_its_first_owner() {
        let (dir, _remote) = hosting_as("p-dana");

        assert_eq!(keeper(&dir, "dana"), Keeper::Here);
        assert_eq!(keeper(&dir, "alice"), Keeper::Elsewhere("alice".into()));
        assert_eq!(Roster::read(dir.path()).unwrap().keeper(None), Keeper::Here);
    }

    fn following<'a>(roster: &'a Roster, by_you: Option<&[&str]>) -> Following<'a> {
        Following {
            roster: Some(roster),
            published_by_you: by_you.map(|by| by.iter().map(|herd| herd.to_string()).collect()),
        }
    }

    #[test]
    fn a_follower_acts_only_on_a_herd_naming_its_person_that_no_machine_of_theirs_publishes() {
        let roster = Roster::of_cloud_people(Some("p-bob"));
        let bobs = following(&roster, Some(&["alpha"]));
        assert_eq!(bobs.acts("beta", Some("bob")), Acts::Here);
        assert_eq!(bobs.acts("beta", Some("p-bob")), Acts::Here);
        assert_eq!(bobs.acts("alpha", Some("bob")), Acts::Publisher);
        assert_eq!(bobs.acts("beta", None), Acts::Publisher);
        for no_one in ["zed", "carol"] {
            assert_eq!(bobs.acts("beta", Some(no_one)), Acts::Publisher, "{no_one}");
        }
        let alice = Acts::Keeper("alice".into());
        assert_eq!(bobs.acts("alpha", Some("p-alice")), alice);
    }

    #[test]
    fn a_follower_the_authority_tells_too_little_never_acts() {
        let keeper = Acts::Keeper("bob".into());
        let bob = Roster::of_cloud_people(Some("p-bob"));
        let unsaid = following(&bob, None);
        assert_eq!(unsaid.acts("beta", Some("p-bob")), keeper);
        assert_eq!(unsaid.acts("beta", None), Acts::Publisher);
        let unnamed = Roster::of_cloud_people(None);
        let no_one = following(&unnamed, Some(&[]));
        assert_eq!(no_one.acts("beta", Some("bob")), keeper);
        let no_people = Following {
            roster: None,
            published_by_you: Some(BTreeSet::new()),
        };
        assert_eq!(no_people.acts("beta", Some("bob")), keeper);
    }

    #[test]
    fn a_follower_tells_which_herds_its_person_keeps_or_that_it_cant() {
        let roster = Roster::of_cloud_people(Some("p-bob"));
        let bobs = following(&roster, Some(&["alpha"]));
        for named in ["bob", "p-bob"] {
            assert_eq!(bobs.keeps("alpha", Some(named)), Some(true));
            assert_eq!(bobs.keeps("beta", Some(named)), Some(true));
        }
        assert_eq!(bobs.keeps("alpha", Some("alice")), Some(false));
        // No one's, so its publisher's.
        for setting in [None, Some("zed"), Some("carol")] {
            assert_eq!(bobs.keeps("alpha", setting), Some(true), "{setting:?}");
            assert_eq!(bobs.keeps("beta", setting), Some(false), "{setting:?}");
        }

        let unsaid = following(&roster, None);
        assert_eq!(unsaid.keeps("alpha", None), None);
        assert_eq!(unsaid.keeps("alpha", Some("bob")), Some(true));
        let unnamed = Roster::of_cloud_people(None);
        let no_one = following(&unnamed, Some(&["alpha"]));
        assert_eq!(no_one.keeps("alpha", Some("bob")), None);
        let no_people = Following {
            roster: None,
            published_by_you: Some(BTreeSet::from(["alpha".to_string()])),
        };
        assert_eq!(no_people.keeps("alpha", Some("bob")), None);
        assert_eq!(no_people.keeps("alpha", None), Some(true));
    }

    #[test]
    fn a_login_a_removed_person_had_names_the_current_person_with_it() {
        let person = |id: &str, name: &str| json!({"id": id, "name": name, "role": "operator"});
        let mut left = person("p-2", "bob");
        left["removed_at"] = json!("2026-12-17T20:00:00Z");
        let mut gone = person("p-4", "carol");
        gone["removed_at"] = json!("2026-12-17T20:00:00Z");
        let owner = json!({"id": "p-1", "name": "alice", "role": "owner"});
        let people = json!([owner, left, person("p-3", "bob"), gone]);
        let dir = tempfile::tempdir().unwrap();
        let _remote = RemoteAuthority::hosting(dir.path(), people, "p-1");

        for named in ["bob", "Bob", "p-3"] {
            assert_eq!(keeper(&dir, named), Keeper::Elsewhere("bob".into()));
        }
        assert_eq!(keeper(&dir, "p-2"), Keeper::Removed("bob".into()));
        assert_eq!(keeper(&dir, "carol"), Keeper::Removed("carol".into()));
        let roster = Roster::read(dir.path()).unwrap();
        assert_eq!(roster.acting_keeper(Some("bob")).unwrap().id, "p-3");
    }

    #[test]
    fn a_keeper_named_by_id_survives_a_login_rename_and_one_named_by_login_does_not() {
        let (dir, remote) = hosting_as("p-alice");
        remote.rename("p-bob", "robert");

        assert_eq!(keeper(&dir, "p-bob"), Keeper::Elsewhere("robert".into()));
        assert_eq!(keeper(&dir, "bob"), Keeper::Unknown("bob".into()));
    }

    #[test]
    fn the_last_people_read_are_used_while_the_remote_authority_cant_be_reached() {
        let (dir, mut remote) = hosting_as("p-dana");
        Roster::read(dir.path()).unwrap();
        remote.stop();

        assert_eq!(keeper(&dir, "bob"), Keeper::Elsewhere("bob".into()));
        assert_eq!(keeper(&dir, "dana"), Keeper::Here);
        assert_eq!(Roster::read(dir.path()).unwrap().people(), 3);
    }

    #[test]
    fn with_no_people_ever_read_from_the_remote_authority_the_local_ones_are_used() {
        let (dir, mut remote) = hosting_as("p-dana");
        remote.stop();

        assert_eq!(keeper(&dir, "bob"), Keeper::Unknown("bob".into()));
        assert_eq!(Roster::read(dir.path()).unwrap().people(), 1);
    }

    #[test]
    fn people_kept_from_one_authority_are_not_another_ones() {
        let (dir, mut remote) = hosting_as("p-dana");
        Roster::read(dir.path()).unwrap();
        remote.stop();
        let config = dir.path().join("config.toml");
        crate::config::set_hosted_authority(&config, "https://127.0.0.1:1").unwrap();

        assert_eq!(keeper(&dir, "bob"), Keeper::Unknown("bob".into()));
    }

    #[test]
    fn a_joined_machine_reads_no_people_from_its_authority() {
        let (dir, _remote) = hosting_as("p-dana");
        let config = dir.path().join("config.toml");
        let url = crate::config::hosted_authority(&config).unwrap().unwrap();
        std::fs::write(&config, format!("authority = {url:?}\n")).unwrap();

        assert_eq!(keeper(&dir, "bob"), Keeper::Unknown("bob".into()));
    }
}
