//! The removals a host still on `[authority] url` began to publish, kept in
//! the state dir so that a feed, and a host started later, know them too.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// `$STATE/authority/removing.json`: the herds published to `url` whose
/// removal was begun. Whether it landed may be unknown, so it is finished
/// whatever is made under the name since, and a herd here of that name is a
/// new one and private (D508 item 14). Only `loopherd host` writes it.
pub struct Begun {
    path: PathBuf,
    url: String,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Kept {
    #[serde(deserialize_with = "crate::serve::kept_url")]
    url: String,
    herds: BTreeSet<String>,
}

impl Begun {
    pub fn new(state: &Path, url: &str) -> Begun {
        Begun {
            path: state.join("authority").join("removing.json"),
            url: url.into(),
        }
    }

    pub fn herds(&self) -> Result<BTreeSet<String>> {
        let read = || {
            format!(
                "read {}, which keeps the removals begun; docs/authority.md says when to delete it, \
                 and when to write config.toml yourself (\"An unreadable removing.json\")",
                self.path.display()
            )
        };
        let kept: Kept = match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).with_context(read)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Kept::default(),
            Err(e) => return Err(e).with_context(read),
        };
        Ok(match kept.url == self.url {
            true => kept.herds,
            false => BTreeSet::new(),
        })
    }

    /// Adds `herds`, on disk before it returns, and gives those it lacked.
    pub fn add(&self, herds: &[String]) -> Result<Vec<String>> {
        let mut kept = self.herds()?;
        let new = herds.iter().filter(|herd| !kept.contains(*herd)).cloned();
        let new: Vec<String> = new.collect();
        if !new.is_empty() {
            kept.extend(new.iter().cloned());
            self.write(kept)?;
        }
        Ok(new)
    }

    /// Takes out `herds`, just added, as nothing was sent of their removal.
    pub fn take_back(&self, herds: &[String]) -> Result<()> {
        if herds.is_empty() {
            return Ok(());
        }
        let mut kept = self.herds()?;
        kept.retain(|herd| !herds.contains(herd));
        match kept.is_empty() {
            true => self.clear(),
            false => self.write(kept),
        }
    }

    fn write(&self, herds: BTreeSet<String>) -> Result<()> {
        let kept = Kept {
            url: self.url.clone(),
            herds,
        };
        crate::joined::write_replacing_flushed(&self.path, &serde_json::to_string(&kept)?)
    }

    /// Forgets them all, as once `config.toml` itself says what is shared.
    pub fn clear(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", self.path.display()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removal_begun_under_another_spelling_of_the_authority_is_still_known() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("authority")).unwrap();
        let kept = r#"{"url": "https://Cloud.Example:443", "herds": ["alpha"]}"#;
        std::fs::write(dir.path().join("authority/removing.json"), kept).unwrap();

        let begun = Begun::new(dir.path(), "https://cloud.example:443");

        assert_eq!(begun.herds().unwrap(), BTreeSet::from(["alpha".into()]));
    }

    #[test]
    fn taking_back_leaves_only_what_was_begun_before() {
        let dir = tempfile::tempdir().unwrap();
        let begun = Begun::new(dir.path(), "https://a:443");
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(begun.add(&names(&["alpha"])).unwrap(), ["alpha"]);
        let new = begun.add(&names(&["alpha", "beta"])).unwrap();
        assert_eq!(new, ["beta"]);

        begun.take_back(&new).unwrap();
        assert_eq!(begun.herds().unwrap(), BTreeSet::from(["alpha".into()]));

        begun.take_back(&names(&["alpha"])).unwrap();
        assert!(!begun.path.exists());
    }
}
