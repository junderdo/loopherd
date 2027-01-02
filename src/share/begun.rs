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

    /// Adds `herds`, on disk before it returns.
    pub fn add(&self, herds: &[String]) -> Result<()> {
        let mut kept = self.herds()?;
        let before = kept.len();
        kept.extend(herds.iter().cloned());
        if kept.len() == before {
            return Ok(());
        }
        let kept = Kept {
            url: self.url.clone(),
            herds: kept,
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
