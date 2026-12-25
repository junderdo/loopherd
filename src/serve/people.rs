//! The people of the remote authority this machine hosts its herds on, read
//! from its `GET /v1/people` (D446 item 13, D496) and kept in the config dir's
//! `authority/people.json` for when it can't be reached.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::client::{Address, RemoteLog};
use super::join::client;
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
    url: String,
    people: Vec<Person>,
    you: Option<String>,
}

/// The people of the remote authority `config_dir`'s `[authority] url` names:
/// as it lists them now, else as last read. `None` on a machine with no such
/// URL, when the authority has no such list, or when it can't be read and
/// never was.
pub fn remote_people(config_dir: &Path) -> Option<RemotePeople> {
    let config = config_dir.join("config.toml");
    let url = crate::config::hosted_authority(&config).ok()??;
    let earlier = kept(config_dir).filter(|kept| kept.url == url);
    let (now, unread) = match read(config_dir, &url) {
        Ok(None) => return None,
        Ok(Some(now)) => {
            if earlier.as_ref() != Some(&now)
                && let Ok(text) = serde_json::to_string_pretty(&now)
            {
                // A sandboxed member can't write it; the list just read serves it all the same.
                let _ = write_private(&file(config_dir), &text);
            }
            (now, None)
        }
        Err(e) => (
            earlier?,
            Some(format!(
                "showing the people last read from {url}, which can't be read now: {e:#}"
            )),
        ),
    };
    Some(RemotePeople {
        people: now.people,
        you: now.you,
        unread,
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
    let log = RemoteLog::new(address, certificate, client.token)?;
    let Some(mut listing) = log.people()? else {
        return Ok(None);
    };
    for person in listing["people"].as_array_mut().into_iter().flatten() {
        as_known_role(&mut person["role"]);
    }
    listing["url"] = json!(url);
    serde_json::from_value(listing)
        .map(Some)
        .context("read its list of people")
}

/// Reads a role this version doesn't know as an operator's, as a request's stamped one is.
fn as_known_role(role: &mut Value) {
    if serde_json::from_value::<Role>(role.clone()).is_err() {
        *role = json!(Role::Operator);
    }
}
