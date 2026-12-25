//! The authority's trust: the pending pairing code in `pairing.json`, and the people and their paired devices in `devices.json`, both under the config dir's `authority/`. Each file holds SHA-256 hashes, never a code or token, and is read on every request so a revoked device stops at once.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::identity::hex;
use crate::herd_state;
use crate::lock::{self, Lock};
use crate::platform;
use crate::replace;

/// How long a pairing code stays good.
pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_DEVICE_NAME: usize = 64;

pub struct Trust {
    dir: PathBuf,
    owner_name: String,
}

#[derive(Default, Deserialize, Serialize)]
struct Store {
    #[serde(default)]
    people: Vec<Person>,
    #[serde(default)]
    devices: Vec<Device>,
}

/// Who a device belongs to (D278 item 1). The ID is the identity; the name is what humans type.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<String>,
    /// RFC 3339, UTC; a removed person still names history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Operator,
}

/// Who holds a paired device's token: what `serve` vouches for on each request (D278 item 6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    /// The [`Person::id`]; `None` for a device from before people, which acts as an owner.
    pub person: Option<String>,
    pub device: String,
    pub role: Role,
    /// Paired by the phone page, so its token opens only the `/v1/phone/` endpoints.
    pub phone: bool,
}

impl Holder {
    /// Refuses a body whose verb or kind this holder's role may not write, or
    /// an operator's that clears a live or future-dated reservation (D476), and
    /// stamps a `request` or `request.done` with their `actor`; any other body
    /// is left as sent.
    pub fn stamp(&self, body: &mut serde_json::Value) -> Result<(), String> {
        match body["kind"].as_str() {
            Some("request") => {
                let verb = body["verb"].as_str().unwrap_or_default();
                if !self.role.may(verb) {
                    return Err(format!("an operator may not send a {verb:?} request"));
                }
            }
            Some("request.done") if self.role != Role::Owner => {
                return Err("an operator may not answer a request".into());
            }
            Some("request.done") => {}
            Some("reservation.cleared")
                if self.role != Role::Owner
                    && herd_state::clears_too_soon(body, SystemTime::now()) =>
            {
                return Err("an operator may not clear a reservation that is still live, or dated ahead of \
                     the authority's clock".into());
            }
            kind => {
                let kind = kind.unwrap_or_default();
                return match self.role.may_write(kind) {
                    true => Ok(()),
                    false => Err(format!("an operator may not write a {kind:?} event")),
                };
            }
        }
        body["actor"] =
            serde_json::json!({"person": self.person, "device": self.device, "role": self.role});
        Ok(())
    }
}

/// A new pairing code and the person whose device it pairs.
pub struct Issued {
    pub code: String,
    pub person: Person,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub token_sha256: String,
    /// RFC 3339, UTC.
    #[serde(default)]
    pub paired_at: String,
    /// The [`Person::id`] the device belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// RFC 3339, UTC; a revoked device's token is refused, and the entry stays as history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    /// The serving machine's own CLI, which `serve` pairs itself under its label.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
    /// Paired by the phone page; a phone paired before this was recorded has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub phone: bool,
}

/// A person and the names of their devices still paired.
#[derive(Debug)]
pub struct PersonView {
    pub person: Person,
    pub devices: Vec<String>,
}

/// Why a change to people was refused; each names who it concerns.
#[derive(Debug, PartialEq, Eq)]
pub enum PeopleRefused {
    NoSuchPerson(String),
    Removed(String),
    LastOwner(String),
    /// The person and the herds they keep.
    Keeper(String, Vec<String>),
    BadGithubLogin(String),
}

impl std::fmt::Display for PeopleRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            PeopleRefused::NoSuchPerson(name) => write!(f, "no person named {name}"),
            PeopleRefused::Removed(name) => write!(f, "{name} is already removed"),
            PeopleRefused::LastOwner(name) => write!(
                f,
                "{name} is the authority's last owner; make another person an owner first"
            ),
            PeopleRefused::Keeper(name, herds) => write!(
                f,
                "{name} keeps {}; give those herds another keeper first",
                herds.join(", ")
            ),
            PeopleRefused::BadGithubLogin(login) => write!(
                f,
                "{login:?} is not a GitHub login: 1 to 39 letters, digits or -, not starting with -"
            ),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Pending {
    code_sha256: String,
    /// Seconds since the Unix epoch.
    expires_at: u64,
    /// The [`Person::id`] the paired device will belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    person: Option<String>,
}

/// Why a pairing was refused, as `docs/protocol.md`'s error codes name it.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    BadDeviceName,
    BadCode,
    DeviceExists,
    /// The name is the serving machine's own, which only its loopback device takes.
    OwnName,
    /// A revoked device of a person the code isn't for had the name; whoever took it would host its
    /// members. Holds that person's name, when they are on record.
    NameOfAnother(Option<String>),
}

impl Trust {
    /// The trust kept in `dir`, whose owner person, when one must be made, is named from `$USER`.
    pub fn at(dir: PathBuf) -> Self {
        Trust {
            dir,
            owner_name: default_person_name(),
        }
    }

    /// Who holds the paired device `token` was issued to; `None` once it is revoked,
    /// or when it names a person not on record.
    /// A device from before people acts as an owner, as [`Trust::adopt`] will make it.
    pub fn authorize(&self, token: &str) -> Result<Option<Holder>> {
        let wanted = token_sha256(token);
        let store = self.store()?;
        let Some(device) = store
            .devices
            .iter()
            .filter(|d| d.is_paired())
            .find(|d| d.token_sha256.eq_ignore_ascii_case(&wanted))
        else {
            return Ok(None);
        };
        let role = match &device.person {
            None => Role::Owner,
            Some(id) => match store.people.iter().find(|p| p.id == *id) {
                Some(person) => person.role,
                None => return Ok(None),
            },
        };
        Ok(Some(Holder {
            person: device.person.clone(),
            device: device.name.clone(),
            role,
            phone: device.phone,
        }))
    }

    /// Makes a new pairing code for `person`'s next device, good once until [`CODE_LIFETIME`] after `now`, replacing any pending one.
    /// A name no one has yet becomes a new operator; `None` picks the owner person.
    pub fn issue(&self, now: SystemTime, person: Option<&str>) -> Result<Issued> {
        if let Some(name) = person {
            ensure!(
                is_device_name(name),
                "a person's name is 1 to 64 letters, digits, -, _ or ., starting with a letter or digit"
            );
        }
        let _held = self.lock()?;
        let mut store = self.store()?;
        let person = match person {
            Some(name) => store.named_or_new(name, Role::Operator),
            None => store.owner_or_new(&self.owner_name),
        }
        .clone();
        self.save(&store)?;
        let code = new_code();
        let pending = Pending {
            code_sha256: code_sha256(&canonical(&code).expect("a new code reads back")),
            expires_at: unix_seconds(now + CODE_LIFETIME),
            person: Some(person.id.clone()),
        };
        write_private(&self.pairing_file(), &serde_json::to_string(&pending)?)?;
        Ok(Issued { code, person })
    }

    /// Trades the pending `code` for a new token paired as `device`, a `phone` or not; the code is spent only when it pairs.
    pub fn redeem(
        &self,
        code: &str,
        device: &str,
        phone: bool,
        now: SystemTime,
    ) -> Result<Result<String, Refused>> {
        if !is_device_name(device) {
            return Ok(Err(Refused::BadDeviceName));
        }
        let _held = self.lock()?;
        let Some(pending) = self.pending()? else {
            return Ok(Err(Refused::BadCode));
        };
        if unix_seconds(now) >= pending.expires_at {
            self.spend_code()?;
            return Ok(Err(Refused::BadCode));
        }
        let matches = canonical(code).is_some_and(|code| code_sha256(&code) == pending.code_sha256);
        if !matches {
            return Ok(Err(Refused::BadCode));
        }
        let mut store = self.store()?;
        if store.devices.iter().any(|d| d.local && d.name == device) {
            return Ok(Err(Refused::OwnName));
        }
        if store
            .devices
            .iter()
            .any(|d| d.is_paired() && d.name == device)
        {
            return Ok(Err(Refused::DeviceExists));
        }
        let person = match pending.person {
            Some(id) if store.people.iter().any(|p| p.id == id) => id,
            Some(_) => return Ok(Err(Refused::BadCode)),
            None => store.owner_or_new(&self.owner_name).id.clone(),
        };
        if let Some(earlier) = store
            .devices
            .iter()
            .find(|d| d.name == device && d.person.as_deref() != Some(person.as_str()))
        {
            let whose = (store.people.iter())
                .find(|p| Some(&p.id) == earlier.person.as_ref())
                .map(|p| p.name.clone());
            return Ok(Err(Refused::NameOfAnother(whose)));
        }
        if let Some(back) = store.people.iter_mut().find(|p| p.id == person) {
            back.removed_at = None;
        }
        let token = new_token();
        store.devices.push(Device {
            name: device.to_string(),
            token_sha256: token_sha256(&token),
            paired_at: rfc3339(now),
            person: Some(person),
            revoked_at: None,
            local: false,
            phone,
        });
        self.save(&store)?;
        self.spend_code()?;
        Ok(Ok(token))
    }

    /// Pairs the serving machine's own CLI as `label`, under the owner person,
    /// with a new token, and returns it. Its earlier token stops working, and
    /// a device another pairing gave that name is revoked, since only `serve`
    /// answers as `label`; whether one was is returned too.
    pub fn pair_local(&self, label: &str, now: SystemTime) -> Result<(String, bool)> {
        let _held = self.lock()?;
        let mut store = self.store()?;
        store.devices.retain(|d| !d.local);
        let at = rfc3339(now);
        let mut revoked = false;
        for device in store
            .devices
            .iter_mut()
            .filter(|d| d.is_paired() && d.name == label)
        {
            device.revoked_at = Some(at.clone());
            revoked = true;
        }
        let owner = store.owner_or_new(&self.owner_name).id.clone();
        let token = new_token();
        store.devices.push(Device {
            name: label.to_string(),
            token_sha256: token_sha256(&token),
            paired_at: rfc3339(now),
            person: Some(owner),
            revoked_at: None,
            local: true,
            phone: false,
        });
        self.save(&store)?;
        Ok((token, revoked))
    }

    /// Unpairs the serving machine's own CLI, for a `serve` with no label to pair it as.
    pub fn unpair_local(&self) -> Result<()> {
        let _held = self.lock()?;
        let mut store = self.store()?;
        if store.devices.iter().any(|d| d.local) {
            store.devices.retain(|d| !d.local);
            self.save(&store)?;
        }
        Ok(())
    }

    /// Makes the owner person from `$USER` when the authority has no owner, and moves every device
    /// that has no person to them: how a store from before people gets them (D278 item 1). Changes
    /// nothing once there is an owner and every device has a person.
    pub fn adopt(&self) -> Result<()> {
        let _held = self.lock()?;
        let mut store = self.store()?;
        let has_owner = store.people.iter().any(Person::owns);
        if has_owner && store.devices.iter().all(|d| d.person.is_some()) {
            return Ok(());
        }
        let owner = store.owner_or_new(&self.owner_name).id.clone();
        for device in store.devices.iter_mut().filter(|d| d.person.is_none()) {
            device.person = Some(owner.clone());
        }
        self.save(&store)
    }

    /// The paired devices, oldest pairing first; revoked ones are left out.
    pub fn devices(&self) -> Result<Vec<Device>> {
        let mut devices = self.store()?.devices;
        devices.retain(Device::is_paired);
        Ok(devices)
    }

    /// Everyone, removed people included, in the order they were added.
    pub fn people(&self) -> Result<Vec<PersonView>> {
        let store = self.store()?;
        Ok(store
            .people
            .iter()
            .map(|person| PersonView {
                person: person.clone(),
                devices: store
                    .paired_to(&person.id)
                    .map(|d| d.name.clone())
                    .collect(),
            })
            .collect())
    }

    /// Unpairs `device`; false when no paired device has that name. Its token stops working at once.
    pub fn revoke(&self, device: &str) -> Result<bool> {
        let _held = self.lock()?;
        let mut store = self.store()?;
        let now = rfc3339(SystemTime::now());
        let Some(found) = store
            .devices
            .iter_mut()
            .find(|d| d.is_paired() && d.name == device)
        else {
            return Ok(false);
        };
        found.revoked_at = Some(now);
        self.save(&store)?;
        Ok(true)
    }

    /// Changes `name`'s role, and links their GitHub login (an empty one unlinks it); refused when it would leave no owner.
    pub fn set_person(
        &self,
        name: &str,
        role: Option<Role>,
        github: Option<&str>,
    ) -> Result<Result<Person, PeopleRefused>> {
        if let Some(login) = github.filter(|login| !login.is_empty() && !is_github_login(login)) {
            return Ok(Err(PeopleRefused::BadGithubLogin(login.to_string())));
        }
        let _held = self.lock()?;
        let mut store = self.store()?;
        let Some(at) = position_named(&store.people, name) else {
            return Ok(Err(PeopleRefused::NoSuchPerson(name.to_string())));
        };
        if role == Some(Role::Operator) && store.is_last_owner(at) {
            return Ok(Err(PeopleRefused::LastOwner(name.to_string())));
        }
        let person = &mut store.people[at];
        if let Some(role) = role {
            person.role = role;
        }
        if let Some(login) = github {
            person.github = Some(login.to_string()).filter(|login| !login.is_empty());
        }
        let person = person.clone();
        self.save(&store)?;
        Ok(Ok(person))
    }

    /// Revokes every device of `name`'s, spends a pending code for their next device, and marks
    /// them removed, returning the devices revoked.
    /// `keepers` pairs each herd with its `keeper`, a person's name or ID; refused while `name` keeps
    /// any, or when it would leave no owner.
    pub fn remove_person(
        &self,
        name: &str,
        keepers: &[(String, String)],
    ) -> Result<Result<Vec<String>, PeopleRefused>> {
        let _held = self.lock()?;
        let mut store = self.store()?;
        let Some(at) = position_named(&store.people, name) else {
            return Ok(Err(PeopleRefused::NoSuchPerson(name.to_string())));
        };
        let person = store.people[at].clone();
        if person.removed_at.is_some() {
            return Ok(Err(PeopleRefused::Removed(name.to_string())));
        }
        if store.is_last_owner(at) {
            return Ok(Err(PeopleRefused::LastOwner(name.to_string())));
        }
        let kept: Vec<String> = keepers
            .iter()
            .filter(|(_, keeper)| {
                person_by_name_or_id(&store.people, keeper).is_some_and(|p| p.id == person.id)
            })
            .map(|(herd, _)| herd.clone())
            .collect();
        if !kept.is_empty() {
            return Ok(Err(PeopleRefused::Keeper(name.to_string(), kept)));
        }
        let now = rfc3339(SystemTime::now());
        let mut revoked = Vec::new();
        for device in store.devices.iter_mut() {
            if device.is_paired() && device.person.as_deref() == Some(person.id.as_str()) {
                device.revoked_at = Some(now.clone());
                revoked.push(device.name.clone());
            }
        }
        store.people[at].removed_at = Some(now);
        self.save(&store)?;
        if self.pending()?.and_then(|p| p.person) == Some(person.id) {
            self.spend_code()?;
        }
        Ok(Ok(revoked))
    }

    fn pending(&self) -> Result<Option<Pending>> {
        let Some(text) = read_if_present(&self.pairing_file())? else {
            return Ok(None);
        };
        let pending = serde_json::from_str(&text)
            .with_context(|| format!("parse {}", self.pairing_file().display()))?;
        Ok(Some(pending))
    }

    fn spend_code(&self) -> Result<()> {
        match std::fs::remove_file(self.pairing_file()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", self.pairing_file().display()))
            }
            _ => Ok(()),
        }
    }

    fn store(&self) -> Result<Store> {
        let Some(text) = read_if_present(&self.devices_file())? else {
            return Ok(Store::default());
        };
        serde_json::from_str(&text)
            .with_context(|| format!("parse {}", self.devices_file().display()))
    }

    fn save(&self, store: &Store) -> Result<()> {
        write_private(&self.devices_file(), &serde_json::to_string_pretty(store)?)
    }

    fn lock(&self) -> Result<Lock> {
        platform::create_private_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        let path = self.dir.join("trust.lock");
        let file = lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        Lock::wait(file, lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }

    fn devices_file(&self) -> PathBuf {
        self.dir.join("devices.json")
    }

    fn pairing_file(&self) -> PathBuf {
        self.dir.join("pairing.json")
    }
}

impl Store {
    fn paired_to<'a>(&'a self, person: &'a str) -> impl Iterator<Item = &'a Device> {
        self.devices
            .iter()
            .filter(move |d| d.is_paired() && d.person.as_deref() == Some(person))
    }

    fn is_last_owner(&self, at: usize) -> bool {
        self.people[at].owns() && self.people.iter().filter(|p| p.owns()).count() == 1
    }

    fn named_or_new(&mut self, name: &str, role: Role) -> &Person {
        match position_named(&self.people, name) {
            Some(at) => &self.people[at],
            None => self.add_person(name, role),
        }
    }

    /// The first owner still on the authority, made from `name` when there is none.
    fn owner_or_new(&mut self, name: &str) -> &Person {
        match self.people.iter().position(Person::owns) {
            Some(at) => &self.people[at],
            None => {
                let name = self.free_name(name);
                self.add_person(&name, Role::Owner)
            }
        }
    }

    /// `name`, or `name-2`, `name-3` … when someone already has it.
    fn free_name(&self, name: &str) -> String {
        let taken = |candidate: &str| position_named(&self.people, candidate).is_some();
        (1..)
            .map(|n| match n {
                1 => name.to_string(),
                n => format!("{name}-{n}"),
            })
            .find(|candidate| !taken(candidate))
            .expect("some suffix is free")
    }

    fn add_person(&mut self, name: &str, role: Role) -> &Person {
        self.people.push(Person {
            id: new_person_id(),
            name: name.to_string(),
            role,
            github: None,
            removed_at: None,
        });
        self.people.last().expect("just pushed")
    }
}

/// Where the person named `name` is, ignoring case. An exact match wins, since
/// a store from before D419 may hold two names that differ only by case.
fn position_named(people: &[Person], name: &str) -> Option<usize> {
    people.iter().position(|p| p.name == name).or_else(|| {
        people
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(name))
    })
}

/// The person a herd's `keeper` names, by ID or by name ignoring case. A name goes to someone
/// not removed first: on a remote authority, a person invited back has their old name and a new ID.
pub fn person_by_name_or_id<'a>(people: &'a [Person], named: &str) -> Option<&'a Person> {
    let by_name = |removed: bool| {
        let among = || {
            people
                .iter()
                .filter(move |p| p.removed_at.is_some() == removed)
        };
        among()
            .find(|p| p.name == named)
            .or_else(|| among().find(|p| p.name.eq_ignore_ascii_case(named)))
    };
    people
        .iter()
        .find(|p| p.id == named)
        .or_else(|| by_name(false))
        .or_else(|| by_name(true))
}

/// The event kinds an operator's own commands write besides requests (D419):
/// the steps their `feed` leaves waiting, and a dead reservation `release` ends.
const OPERATOR_KINDS: [&str; 3] = ["wait.set", "wait.cleared", "reservation.cleared"];

/// The request verbs D277 gives a joined client, all of them operators' rights (D278 item 2),
/// `reserve`, as feeding is (D369 item 8), `herd_get`, which reads what the fold serves them (D411), `shepherd_claim` and `shepherd_reply`, as an operator
/// may keep a herd (D409).
const OPERATOR_VERBS: [&str; 9] = [
    "tell",
    "feed",
    "pause",
    "resume",
    "mark_read",
    "reserve",
    "shepherd_claim",
    "shepherd_reply",
    crate::host_loop::requests::HERD_GET,
];

impl Role {
    /// Whether a person with this role may write an event of `kind`, requests and
    /// their answers aside; any kind an operator doesn't hold is an owner's.
    fn may_write(self, kind: &str) -> bool {
        self == Role::Owner || OPERATOR_KINDS.contains(&kind)
    }

    /// Whether a person with this role may send a request with `verb`; any verb an operator
    /// doesn't hold is an owner's. A host verb is anyone's here, since the runner checks the
    /// sending device hosts the member it writes (D369 item 8).
    pub fn may(self, verb: &str) -> bool {
        self == Role::Owner
            || OPERATOR_VERBS.contains(&verb)
            || crate::host_loop::requests::HOST_VERBS.contains(&verb)
    }
}

impl Device {
    pub fn is_paired(&self) -> bool {
        self.revoked_at.is_none()
    }
}

impl Person {
    fn owns(&self) -> bool {
        self.role == Role::Owner && self.removed_at.is_none()
    }
}

fn rfc3339(at: SystemTime) -> String {
    humantime::format_rfc3339_seconds(at).to_string()
}

/// 1 to 39 ASCII letters, digits or `-`, not starting with `-`, as GitHub allows.
fn is_github_login(login: &str) -> bool {
    login.len() <= 39
        && login.starts_with(|c: char| c.is_ascii_alphanumeric())
        && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn new_person_id() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the system's random source");
    format!("p-{}", hex(&bytes))
}

/// `$USER` (`$USERNAME` on Windows) made into a person's name, or `owner` when neither makes one.
pub fn default_person_name() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let name: String = user
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() || "-_.".contains(c) {
            true => c,
            false => '-',
        })
        .take(MAX_DEVICE_NAME)
        .collect();
    match is_device_name(&name) {
        true => name,
        false => "owner".to_string(),
    }
}

pub fn token_sha256(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn code_sha256(canonical: &str) -> String {
    hex(&Sha256::digest(canonical.as_bytes()))
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the system's random source");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 1 to 64 ASCII letters, digits, `-`, `_` or `.`, starting with a letter or digit.
pub fn is_device_name(name: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    name.len() <= MAX_DEVICE_NAME
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(allowed)
}

fn unix_seconds(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn read_if_present(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Replaces `path` whole, so a reader never sees half a file, with one only its owner reads.
pub fn write_private(path: &Path, text: &str) -> Result<()> {
    let written = || format!("write {}", path.display());
    let dir = path.parent().context("a file with no directory")?;
    platform::create_private_dir_all(dir).with_context(written)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(written)?;
    platform::set_mode(temp.path(), 0o600).with_context(written)?;
    temp.write_all(text.as_bytes()).with_context(written)?;
    temp.as_file().sync_all().with_context(written)?;
    replace::persist(temp.into_temp_path(), path).with_context(written)
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 16;

/// A fresh pairing code: 80 random bits as Crockford base32, in groups of four.
pub fn new_code() -> String {
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("the system's random source");
    let bits = bytes.iter().fold(0u128, |acc, &b| acc << 8 | u128::from(b));
    let chars: Vec<char> = (0..CODE_LEN)
        .map(|i| CROCKFORD[(bits >> (5 * (CODE_LEN - 1 - i)) & 31) as usize] as char)
        .collect();
    chars
        .chunks(4)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// `code` as Crockford decoding reads it, hyphens dropped; `None` if it isn't a code.
pub fn canonical(code: &str) -> Option<String> {
    let read: Option<String> = code
        .chars()
        .filter(|&c| c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'I' | 'L' => Some('1'),
            'O' => Some('0'),
            c if c.is_ascii() && CROCKFORD.contains(&(c as u8)) => Some(c),
            _ => None,
        })
        .collect();
    read.filter(|read| read.len() == CODE_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_reads_as_crockford_does_ignoring_case_and_hyphens() {
        assert_eq!(
            canonical("7k2m-qx9d-4rtw-h0bz").as_deref(),
            Some("7K2MQX9D4RTWH0BZ")
        );
        assert_eq!(
            canonical("ilo0-0000-0000-0000").as_deref(),
            Some("1100000000000000")
        );
    }

    #[test]
    fn a_code_of_the_wrong_length_or_outside_the_alphabet_is_no_code() {
        assert_eq!(canonical("7K2M-QX9D-4RTW-H0B"), None);
        assert_eq!(canonical("7K2M-QX9D-4RTW-H0BZZ"), None);
        assert_eq!(canonical("7K2M-QX9D-4RTW-H0BU"), None);
        assert_eq!(canonical("7K2M QX9D 4RTW H0BZ"), None);
    }

    #[test]
    fn a_new_code_is_sixteen_crockford_characters_in_groups_of_four() {
        let code = new_code();
        let groups: Vec<&str> = code.split('-').collect();
        assert_eq!(groups.len(), 4, "{code}");
        assert!(groups.iter().all(|g| g.len() == 4), "{code}");
        assert_eq!(canonical(&code), Some(code.replace('-', "")));
        assert_ne!(new_code(), code);
    }
}
