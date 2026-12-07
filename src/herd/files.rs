//! The embedded authority's herd definitions: `<herd>.toml` files, and the
//! prompt files they name, in the config dir's `herds/` (D7).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::authority::{Herds, NoConfigDir};

/// `None` when the environment names no config dir, so every read fails with [`NoConfigDir`].
pub struct FileHerds {
    dir: Option<PathBuf>,
}

impl FileHerds {
    /// The definitions in the config dir `config`'s `herds/`.
    pub fn new(config: &Path) -> Self {
        FileHerds {
            dir: Some(config.join("herds")),
        }
    }

    #[cfg(test)]
    pub fn in_dir(herds: &Path) -> Self {
        FileHerds {
            dir: Some(herds.to_path_buf()),
        }
    }

    pub fn unplaced() -> Self {
        FileHerds { dir: None }
    }

    fn dir(&self) -> Result<&Path> {
        Ok(self.dir.as_deref().ok_or(NoConfigDir)?)
    }
}

impl Herds for FileHerds {
    fn names(&self) -> Result<Vec<String>> {
        let files = herd_files(self.dir()?)?;
        let stems = files.iter().filter_map(|f| f.file_stem());
        Ok(stems.map(|s| s.to_string_lossy().into_owned()).collect())
    }

    fn read(&self, herd: &str) -> Result<String> {
        let file = self.location(herd)?;
        std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))
    }

    fn defines(&self, herd: &str) -> Result<bool> {
        Ok(self.location(herd)?.is_file())
    }

    fn present(&self, herd: &str) -> Result<()> {
        let file = self.location(herd)?;
        std::fs::metadata(&file).with_context(|| format!("read {}", file.display()))?;
        Ok(())
    }

    fn location(&self, herd: &str) -> Result<PathBuf> {
        file_of(self.dir()?, herd)
    }

    fn folder(&self) -> &Path {
        self.dir.as_deref().unwrap_or(Path::new(""))
    }

    fn prompt_location(&self, file: &Path) -> PathBuf {
        self.folder().join(file)
    }

    fn read_prompt(&self, file: &Path) -> std::io::Result<String> {
        std::fs::read_to_string(self.prompt_location(file))
    }
}

/// `herd`'s file in `dir`; fails for a name that can't be a herd's.
pub fn file_of(dir: &Path, herd: &str) -> Result<PathBuf> {
    if !super::is_name(herd) {
        bail!("{herd:?} is not a herd name");
    }
    Ok(dir.join(format!("{herd}.toml")))
}

/// The `*.toml` files in `dir` by herd name, skipping hidden ones; none if `dir` is missing.
pub fn herd_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        entries => entries.with_context(|| format!("read {}", dir.display()))?,
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("read {}", dir.display()))?
            .path();
        let hidden = path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
        if !hidden && path.extension().is_some_and(|e| e == "toml") {
            files.push(path);
        }
    }
    files.sort_by(|a, b| a.file_stem().cmp(&b.file_stem()));
    Ok(files)
}
