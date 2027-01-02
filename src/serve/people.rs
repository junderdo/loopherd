//! The people of the remote authority this machine hosts its herds on, read
//! from its `GET /v1/people` (D446 item 13, D496) and kept in the config dir's
//! `authority/people.json` for when it can't be reached.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::client::{Address, RemoteLog};
use super::join::{Joined, client, token};
use super::trust::{Person, Role, write_private};

/// How long one read may wait on the authority: the commands that ask go on with the kept list.
const WAIT: Duration = Duration::from_secs(5);

/// A remote authority's people.
pub struct RemotePeople {
    pub people: Vec<Person>,
    /// The [`Person::id`] this machine's device belongs to, where the authority said.
    pub you: Option<String>,
    /// Why these are the people last read, when they couldn't be read now.
    pub unread: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Kept {
    /// The authority they were read from.
    #[serde(deserialize_with = "crate::serve::kept_url")]
    url: String,
    people: Vec<Person>,
    you: Option<String>,
}

/// The people of the remote authority `config_dir`'s machine publishes herds
/// to: as it lists them now, else as last read. `None` on a machine that
/// publishes none, when the authority has no such list, or when it can't be read and
/// never was.
pub fn remote_people(config_dir: &Path) -> Option<RemotePeople> {
    hosted_people(config_dir).ok()
}

/// As [`remote_people`], failing with why there are none to give.
pub fn hosted_people(config_dir: &Path) -> Result<RemotePeople> {
    let config = config_dir.join("config.toml");
    let url = crate::config::publishing_authority(&config)?
        .context("this machine publishes its herds to no remote authority")?;
    people_of(config_dir, &url)
}

/// The people the authority at `url`, which this machine is paired with, lists
/// now, else as last read; fails with why there are none to give.
pub fn people_of(config_dir: &Path, url: &str) -> Result<RemotePeople> {
    let earlier = kept(config_dir).filter(|kept| kept.url == url);
    let (now, unread) = match read(config_dir, url) {
        Ok(None) => bail!("{url} has no list of its people"),
        Ok(Some(now)) => {
            if earlier.as_ref() != Some(&now)
                && let Ok(text) = serde_json::to_string_pretty(&now)
            {
                // A sandboxed member can't write it; the list just read serves it all the same.
                let _ = write_private(&file(config_dir), &text);
            }
            (now, None)
        }
        Err(e) => match earlier {
            Some(earlier) => (
                earlier,
                Some(format!(
                    "showing the people last read from {url}, which can't be read now: {e:#}"
                )),
            ),
            None => return Err(e.context(format!("read the people of {url}"))),
        },
    };
    Ok(RemotePeople {
        people: now.people,
        you: now.you,
        unread,
    })
}

/// The people the authority `pairing` is with lists now; fails when it has no
/// such list. Keeps no copy, so it serves the machine that runs `serve` too.
pub fn people_now(pairing: &Joined) -> Result<RemotePeople> {
    let url = &pairing.url;
    let listing = (pairing.log.people()?).with_context(|| format!("{url} has no people list"))?;
    let Kept { people, you, .. } = listed(url, listing)?;
    Ok(RemotePeople {
        people,
        you,
        unread: None,
    })
}

/// Forgets the people kept from an earlier pairing, which another account on the same URL may not share.
pub(super) fn forget(config_dir: &Path) -> Result<()> {
    let file = file(config_dir);
    match std::fs::remove_file(&file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", file.display()))
        }
        _ => Ok(()),
    }
}

fn file(config_dir: &Path) -> PathBuf {
    config_dir.join("authority").join("people.json")
}

fn kept(config_dir: &Path) -> Option<Kept> {
    let text = std::fs::read_to_string(file(config_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The people the authority at `url` lists; `None` when it has no such list.
fn read(config_dir: &Path, url: &str) -> Result<Option<Kept>> {
    let (client, certificate, _) = client(config_dir)?;
    ensure!(
        client.url == url,
        "this machine is paired with {}",
        client.url
    );
    let address = Address::of_url(url)?.waiting_at_most(WAIT);
    let log = RemoteLog::new(address, certificate, token(config_dir, &client)?)?;
    let listing = log.people()?;
    listing.map(|listing| listed(url, listing)).transpose()
}

/// The people in `listing`, the answer of the authority at `url`, whatever its shape.
fn listed(url: &str, mut listing: Value) -> Result<Kept> {
    let fields = (listing.as_object_mut()).context("its list of people isn't an object")?;
    fields.insert("url".into(), json!(url));
    let people = fields.get_mut("people").and_then(Value::as_array_mut);
    for person in people
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        as_known_role(person.entry("role").or_insert(Value::Null));
    }
    serde_json::from_value(listing).context("read its list of people")
}

/// Reads a role this version doesn't know as an operator's, as a request's stamped one is.
fn as_known_role(role: &mut Value) {
    if serde_json::from_value::<Role>(role.clone()).is_err() {
        *role = json!(Role::Operator);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_kept_under_another_spelling_of_the_authority_are_its_people() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("authority")).unwrap();
        let text = r#"{"url": "https://Cloud.Example:443", "people": [], "you": null}"#;
        std::fs::write(file(dir.path()), text).unwrap();

        assert_eq!(kept(dir.path()).unwrap().url, "https://cloud.example:443");
    }
}
