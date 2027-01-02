//! The embedded authority's herd definitions: `<herd>.toml` files, and the
//! prompt files they name, in the config dir's `herds/` (D7).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use std::collections::BTreeSet;

use crate::authority::{
    Backed, Backups, Change, Created, HerdPrompt, Herds, Moved, NewHerdCheck, NoConfigDir,
    Renaming, Step, Stored, move_all, move_back,
};
use crate::lock::Lock;

/// `None` when the environment names no config dir, so every read fails with [`NoConfigDir`].
#[derive(Debug)]
pub struct FileHerds {
    dir: Option<PathBuf>,
    lock_wait: Duration,
    /// Tells this machine's own herds from those it follows, whose files here aren't listed.
    place: Option<crate::joined::Place>,
}

impl FileHerds {
    /// The definitions in the config dir `config`'s `herds/`.
    pub fn new(config: &Path) -> Self {
        FileHerds {
            dir: Some(config.join("herds")),
            lock_wait: crate::lock::BRIEF,
            place: None,
        }
    }

    /// [`FileHerds::new`] listing only the herds that are `place`'s machine's own.
    pub fn private(config: &Path, place: crate::joined::Place) -> Self {
        FileHerds {
            place: Some(place),
            ..FileHerds::new(config)
        }
    }

    /// The definitions' folder on this machine, for `local_paths()`.
    pub fn local_dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn unplaced() -> Self {
        FileHerds {
            dir: None,
            lock_wait: crate::lock::BRIEF,
            place: None,
        }
    }

    fn dir(&self) -> Result<&Path> {
        Ok(self.dir.as_deref().ok_or(NoConfigDir)?)
    }

    /// Waits for the one lock every prompt write takes. It sits in the herds
    /// folder rather than beside each prompt, so a removed prompt leaves no
    /// lock named for it and a symlinked prompt's target folder gets none.
    fn prompts_lock(&self) -> Result<Lock> {
        wait_for(&self.dir()?.join(".prompts.lock"), self.lock_wait)
    }

    /// Waits for the one lock every definition write takes, so a check
    /// across herd files, such as one default per repo, sees no write half done.
    fn definitions_lock(&self) -> Result<Lock> {
        wait_for(&self.dir()?.join(".herds.lock"), self.lock_wait)
    }
}

impl Herds for FileHerds {
    fn names(&self) -> Result<Vec<String>> {
        let files = herd_files(self.dir()?)?;
        let stems = files.iter().filter_map(|f| f.file_stem());
        let names = stems.map(|s| s.to_string_lossy().into_owned());
        let own = |herd: &String| self.place.as_ref().is_none_or(|p| p.is_own(herd));
        Ok(names.filter(own).collect())
    }

    fn read(&self, herd: &str) -> Result<String> {
        let file = self.location(herd)?;
        std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))
    }

    fn defines(&self, herd: &str) -> Result<bool> {
        Ok(self.location(herd)?.is_file())
    }

    fn present(&self, herd: &str) -> Result<bool> {
        let file = self.location(herd)?;
        match std::fs::metadata(&file) {
            Err(e) if fs::symlink_metadata(&file).is_ok() => {
                bail!("read {}: a symlink to nothing: {e}", file.display())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            found => {
                found.with_context(|| format!("read {}", file.display()))?;
                Ok(true)
            }
        }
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

    fn update(&self, herd: &str, change: Change<'_>) -> Result<bool> {
        let file = self.location(herd)?;
        // Renaming over a symlink would replace it, so edit its target.
        let file = fs::canonicalize(&file).with_context(|| format!("read {}", file.display()))?;
        let _all = self.definitions_lock()?;
        // A target symlinked from another config dir is outside that dir's folder lock.
        let _file = lock_beside(&file, self.lock_wait)?;
        let original =
            fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
        match change(&original, &file)? {
            Some(text) => replace(&file, &text).map(|()| true),
            None => Ok(false),
        }
    }

    fn update_prompt(&self, file: &Path, change: Change<'_>) -> Result<bool> {
        let path = self.prompt_location(file);
        let target = fs::canonicalize(&path).with_context(|| format!("read {}", path.display()))?;
        let _lock = self
            .prompts_lock()
            .with_context(|| format!("write {}", path.display()))?;
        let original =
            fs::read_to_string(&target).with_context(|| format!("read {}", path.display()))?;
        match change(&original, &path)? {
            Some(text) => replace(&path, &text).map(|()| true),
            None => Ok(false),
        }
    }

    fn create(
        &self,
        herd: &str,
        definition: &str,
        prompts: &[(&Path, &str)],
        check: NewHerdCheck<'_>,
    ) -> Result<Created> {
        let definition_file = self.location(herd)?;
        let dir = self.dir()?;
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let _all = self.definitions_lock()?;
        check()?;
        let mut written = NewFiles::default();
        let prompts = prompts
            .iter()
            .map(|(file, text)| Ok((self.prompt_location(file), *text)));
        let files = prompts.chain([Ok((definition_file, definition))]);
        for file in files {
            if let Err(e) = file.and_then(|(path, text)| written.new_file(&path, text)) {
                written.undo();
                return Err(e);
            }
        }
        let (lock, bound) = (dir.join(".herds.lock"), self.lock_wait);
        Ok(Created::new(move || {
            let _all = wait_for(&lock, bound);
            written.undo();
        }))
    }

    fn create_prompt(&self, file: &Path, text: &str) -> Result<()> {
        write_new(&self.prompt_location(file), text)
    }

    fn remove_prompt(&self, file: &Path, written: &str) -> Result<()> {
        let path = self.prompt_location(file);
        let read = || format!("read {}", path.display());
        let remove = || format!("remove {}", path.display());
        let _lock = self.prompts_lock().with_context(remove)?;
        if fs::read_to_string(&path).with_context(read)? != written {
            bail!("{}: changed since written", path.display());
        }
        fs::remove_file(&path).with_context(remove)
    }

    fn has_prompt(&self, file: &Path) -> bool {
        fs::symlink_metadata(self.prompt_location(file)).is_ok()
    }

    fn same_prompt(&self, a: &Path, b: &Path) -> bool {
        let (a, b) = (self.prompt_location(a), self.prompt_location(b));
        a == b || fs::canonicalize(&a).is_ok_and(|a| Some(a) == b.canonicalize().ok())
    }

    fn back_up(&self, file: Backed<'_>, backups: &mut Backups) -> Result<()> {
        let file = match file {
            Backed::Definition(herd) => self.location(herd)?,
            Backed::Prompt(file) => self.prompt_location(file),
        };
        // Writes go to a symlink's target, so that is what is kept.
        let file = fs::canonicalize(&file).with_context(|| format!("read {}", file.display()))?;
        let key = file.clone().into_os_string();
        backups.once(key, |now| {
            let backed_up = || format!("back up {}", file.display());
            // Windows refuses a `:` in a file name; `-` keeps one form's stamps sorting by time.
            let stamp = humantime::format_rfc3339_seconds(now)
                .to_string()
                .replace(':', "-");
            // A run in the same second as another adds a suffix, never overwriting its backup.
            for n in 0.. {
                let mut name = file.as_os_str().to_owned();
                name.push(format!(".bak-{stamp}"));
                if n > 0 {
                    name.push(format!("-{n}"));
                }
                let backup = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&name);
                match backup {
                    Ok(mut backup) => {
                        let mut original = fs::File::open(&file).with_context(backed_up)?;
                        std::io::copy(&mut original, &mut backup).with_context(backed_up)?;
                        let permissions =
                            original.metadata().with_context(backed_up)?.permissions();
                        backup
                            .set_permissions(permissions)
                            .with_context(backed_up)?;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e).with_context(backed_up),
                }
            }
            Ok(())
        })
    }

    fn prompt_name(&self, herd: &str, prompt: HerdPrompt) -> String {
        match prompt {
            HerdPrompt::Lead => format!("{herd}-lead.md"),
            HerdPrompt::Grill => format!("{herd}-grill.md"),
            HerdPrompt::GrillBatch => format!("{herd}-grill-batch.md"),
        }
    }

    fn stored(&self, herd: &str) -> Result<Option<Stored>> {
        Stored::at(&self.location(herd)?)
    }

    fn own_prompts(&self, herd: &str, home: &Path) -> Vec<Result<Stored, String>> {
        let (Ok(dir), Ok(file)) = (self.dir(), self.location(herd)) else {
            return vec![];
        };
        let mut named = prompt_files(dir, home, &file).unwrap_or_default();
        named.sort();
        let mut seen = BTreeSet::from([entry(&file)]);
        named
            .into_iter()
            .filter(|n| seen.insert(entry(n)))
            .filter_map(|n| owned_prompt(dir, home, herd, n).transpose())
            .collect()
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        let _all = self.definitions_lock()?;
        let dir = self.dir()?;
        let begun = Unfinished::noted(dir).ok().flatten();
        stored.delete_resolved(dir)?;
        // A later herd of either name isn't the one that rename left partway.
        let of = |herd: &str| file_of(dir, herd).is_ok_and(|f| stored.is_at(&f));
        match begun {
            Some(begun) if of(&begun.old) || of(&begun.new) => Unfinished::remove(dir),
            _ => Ok(()),
        }
    }

    fn renaming(&self, old: &str, new: &str, home: &Path) -> Result<Box<dyn Renaming + '_>> {
        let dir = self.dir()?;
        let (from, to) = (self.location(old)?, self.location(new)?);
        let none = || format!("no herd {old}: no {}", from.display());
        if self.stored(old)?.is_none() && Unfinished::read(dir)?.is_none() {
            bail!(none());
        }
        let _all = self.definitions_lock()?;
        let _prompts = self.prompts_lock()?;
        let resumed = match Unfinished::read(dir)? {
            Some(begun) if begun.old == old && begun.new == new => Some(begun),
            Some(begun) => bail!(
                "refused: renaming {0} to {1} was interrupted; finish it first: \
                 loopherd herd rename {0} {1}",
                begun.old,
                begun.new
            ),
            None => None,
        };
        // Interrupted late, its definition is already `new`'s.
        let here = match self.stored(old)? {
            Some(_) => &from,
            None if resumed.is_some() => &to,
            None => bail!(none()),
        };
        if resumed.is_none() && self.stored(new)?.is_some() {
            bail!("refused: {new} already has a herd file, {}", to.display());
        }
        // A target symlinked from another config dir is outside this folder's lock.
        let target = fs::canonicalize(here).with_context(|| format!("read {}", here.display()))?;
        let _file = lock_beside(&target, self.lock_wait)?;
        let text = fs::read_to_string(here).with_context(|| format!("read {}", here.display()))?;
        let is_resumed = resumed.is_some();
        let (prompts, definition, kept) = match resumed {
            Some(begun) => (begun.prompts, begun.definition, vec![]),
            None => {
                let (prompts, kept) = prompts_to_rename(dir, home, here, old, new)?;
                (prompts, Some(Definition::Unmoved), kept)
            }
        };
        let edited = refer_to_renamed(&text, dir, home, &prompts)
            .with_context(|| here.display().to_string())?;
        let mut pairs = prompts.clone();
        pairs.push((from.clone(), to.clone()));
        if !is_resumed {
            move_all(&pairs, Step::Check)?;
        }
        Ok(Box::new(FileRenaming {
            dir,
            from,
            to,
            pairs,
            kept,
            begun: Unfinished {
                old: old.into(),
                new: new.into(),
                prompts,
                definition,
            },
            resumed: is_resumed,
            original: text,
            edited,
            moved: vec![],
            _locks: [_all, _prompts, _file],
        }))
    }

    fn unfinished_rename(&self, old: &str) -> Result<Option<String>> {
        let begun = Unfinished::read(self.dir()?)?;
        Ok(begun
            .filter(|begun| begun.old == old)
            .map(|begun| begun.new))
    }
}

/// The rename begun in a herds folder and not finished, kept there so a
/// rerun can tell what it moved from what an earlier herd left.
#[derive(serde::Serialize, serde::Deserialize)]
struct Unfinished {
    old: String,
    new: String,
    prompts: Vec<FromTo>,
    /// `None` in a note from an older loopherd, which kept no such record.
    definition: Option<Definition>,
}

/// How far an unfinished rename got with the definition, which tells whether
/// the one under the new name is the herd's or was written there by hand.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Definition {
    Unmoved,
    /// About to move, or just moved, and reading as this.
    Moving(String),
    Moved,
}

impl Unfinished {
    fn file(dir: &Path) -> PathBuf {
        dir.join(".renaming.json")
    }

    /// The one in `dir`; none once neither name has a definition to finish
    /// with. One under the new name that the rename didn't put there is another herd's.
    fn read(dir: &Path) -> Result<Option<Unfinished>> {
        let Some(begun) = Self::noted(dir)? else {
            return Ok(None);
        };
        if Stored::at(&file_of(dir, &begun.old)?)?.is_some() {
            return Ok(Some(begun));
        }
        let to = file_of(dir, &begun.new)?;
        let moved = match &begun.definition {
            Some(Definition::Unmoved) => false,
            Some(Definition::Moving(text)) => fs::read_to_string(&to).is_ok_and(|now| now == *text),
            // Without the record, whatever is there may be the herd's.
            Some(Definition::Moved) | None => Stored::at(&to)?.is_some(),
        };
        Ok(moved.then_some(begun))
    }

    /// The one in `dir`, whether or not anything is left to finish with.
    fn noted(dir: &Path) -> Result<Option<Unfinished>> {
        let file = Self::file(dir);
        let text = match fs::read(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            text => text.with_context(|| format!("read {}", file.display()))?,
        };
        let begun =
            serde_json::from_slice(&text).with_context(|| format!("parse {}", file.display()))?;
        Ok(Some(begun))
    }

    fn write(&self, dir: &Path) -> Result<()> {
        let file = Self::file(dir);
        let written = || format!("write {}", file.display());
        let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(written)?;
        temp.write_all(&serde_json::to_vec(self)?)
            .with_context(written)?;
        temp.persist(&file).with_context(written)?;
        Ok(())
    }

    fn remove(dir: &Path) -> Result<()> {
        let file = Self::file(dir);
        match fs::remove_file(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            removed => removed.with_context(|| format!("remove {}", file.display())),
        }
    }
}

/// A [`FileHerds::renaming`].
struct FileRenaming<'a> {
    dir: &'a Path,
    from: PathBuf,
    to: PathBuf,
    /// The prompt files, then the definition.
    pairs: Vec<FromTo>,
    kept: Vec<String>,
    begun: Unfinished,
    resumed: bool,
    original: String,
    /// The definition with its references following, when any has to.
    edited: Option<String>,
    moved: Vec<Moved>,
    _locks: [Lock; 3],
}

impl FileRenaming<'_> {
    fn note(&mut self, definition: Definition) -> Result<()> {
        self.begun.definition = Some(definition);
        self.begun.write(self.dir)
    }
}

impl Renaming for FileRenaming<'_> {
    fn resumed(&self) -> bool {
        self.resumed
    }

    fn begin(&mut self) -> Result<()> {
        self.begun.write(self.dir)
    }

    fn apply(&mut self) -> Result<Vec<Moved>> {
        if Stored::at(&self.from)?.is_some() {
            self.note(Definition::Moving(self.original.clone()))?;
        }
        self.moved = move_all(&self.pairs, Step::Move)?;
        self.note(Definition::Moved)?;
        if let Some(text) = &self.edited {
            replace(&self.to, text)?;
        }
        Ok(self.moved.clone())
    }

    fn undo(&mut self) -> Result<()> {
        let moved = std::mem::take(&mut self.moved);
        let text = match self.edited.is_some() && !moved.is_empty() {
            true => replace(&self.to, &self.original),
            false => Ok(()),
        };
        move_back(&moved).and(text)?;
        // Its failure leaves a note that `finish` removes, or that a definition back under
        // the old name makes good; a full disk, say, is no reason to call this partly renamed.
        let _ = self.note(Definition::Unmoved);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        Unfinished::remove(self.dir)
    }

    fn prompts(&self) -> Vec<PathBuf> {
        let prompts = self.begun.prompts.iter();
        prompts.map(|(_, to)| to.clone()).collect()
    }

    fn kept(&self) -> &[String] {
        &self.kept
    }
}

/// Where a file is, and where a rename puts it.
type FromTo = (PathBuf, PathBuf);

/// Where each prompt file that is `herd_file`'s alone and named for `old`
/// goes to be named for `new`, and why any other named for `old` stays. One
/// outside `dir` is another's to name, so it stays without a word.
fn prompts_to_rename(
    dir: &Path,
    home: &Path,
    herd_file: &Path,
    old: &str,
    new: &str,
) -> Result<(Vec<FromTo>, Vec<String>)> {
    let within = entry(&dir.join("x"));
    let mut seen = BTreeSet::from([entry(herd_file)]);
    let (mut pairs, mut kept) = (vec![], vec![]);
    let named = prompt_files(dir, home, herd_file)
        .with_context(|| format!("read {}", herd_file.display()))?;
    for prompt in named {
        let Some(renamed) = named_for(&prompt, old, new) else {
            continue;
        };
        let real = entry(&prompt);
        if !within.parent().is_some_and(|d| real.starts_with(d)) || !seen.insert(real) {
            continue;
        }
        match owned_prompt(dir, home, old, prompt.clone()) {
            Ok(Some(_)) => pairs.push((prompt.clone(), prompt.with_file_name(renamed))),
            Ok(None) => {}
            Err(why) => kept.push(why),
        }
    }
    Ok((pairs, kept))
}

/// `prompt`'s file name with its leading `old` made `new`: `old-lead.md`,
/// not `older.md`.
fn named_for(prompt: &Path, old: &str, new: &str) -> Option<String> {
    let rest = prompt.file_name()?.to_str()?.strip_prefix(old)?;
    rest.starts_with(['-', '_', '.'])
        .then(|| format!("{new}{rest}"))
}

/// The definition `original` with each `prompt_file` naming the first path
/// of one of `pairs` naming the second, spelled as it was but for the file's
/// name; `None` when none does.
fn refer_to_renamed(
    original: &str,
    dir: &Path,
    home: &Path,
    pairs: &[FromTo],
) -> Result<Option<String>> {
    let mut doc: toml_edit::DocumentMut = original.parse()?;
    let mut edited = false;
    let mut refer = |table: &mut dyn toml_edit::TableLike| {
        let Some(value) = table.get_mut("prompt_file").and_then(|i| i.as_value_mut()) else {
            return;
        };
        let Some(file) = value.as_str() else { return };
        let named = entry(&dir.join(super::expand_home(file, home)));
        let renamed = pairs.iter().find(|(from, _)| entry(from) == named);
        let spelled = renamed.and_then(|(from, to)| {
            let (from, to) = (from.file_name()?.to_str()?, to.file_name()?.to_str()?);
            Some(format!("{}{to}", file.strip_suffix(from)?))
        });
        if let Some(spelled) = spelled {
            let mut new = toml_edit::Value::from(spelled);
            *new.decor_mut() = value.decor().clone();
            *value = new;
            edited = true;
        }
    };
    if let Some(lead) = doc.get_mut("lead").and_then(|i| i.as_table_like_mut()) {
        refer(lead);
    }
    if let Some(templates) = doc.get_mut("template").and_then(|i| i.as_table_like_mut()) {
        for (_, template) in templates.iter_mut() {
            if let Some(template) = template.as_table_like_mut() {
                refer(template);
            }
        }
    }
    Ok(edited.then(|| crate::line_ending::restore(original, &doc.to_string())))
}

/// `path` with its directory resolved, so two spellings of one directory
/// entry compare equal while two symlinks to one file stay apart.
fn entry(path: &Path) -> PathBuf {
    let dir = path.parent().and_then(|d| d.canonicalize().ok());
    match (dir, path.file_name()) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

/// `named` when it is a regular file in `dir` that no herd file but
/// `herd`'s names; `None` when nothing is there.
fn owned_prompt(
    dir: &Path,
    home: &Path,
    herd: &str,
    named: PathBuf,
) -> Result<Option<Stored>, String> {
    let Ok(prompt) = named.canonicalize() else {
        return Ok(None);
    };
    if !prompt.is_file() {
        return Err(format!("{}: not a regular file", named.display()));
    }
    let herds = dir
        .canonicalize()
        .map_err(|e| format!("{}: {e}", named.display()))?;
    if !prompt.starts_with(&herds) {
        return Err(format!("{}: outside {}", named.display(), dir.display()));
    }
    let others = herd_files(dir).map_err(|e| format!("{}: {e:#}", named.display()))?;
    for other in others
        .iter()
        .filter(|o| o.file_stem() != Some(herd.as_ref()))
    {
        let names_it = match prompt_files(dir, home, other) {
            Ok(files) => files
                .iter()
                .any(|f| f.canonicalize().ok() == Some(prompt.clone())),
            Err(_) => true,
        };
        if names_it || other.canonicalize().ok() == Some(prompt.clone()) {
            return Err(format!("{}: {} names it", named.display(), other.display()));
        }
    }
    Stored::at(&named).map_err(|e| format!("{}: {e:#}", named.display()))
}

/// The lead's and every template's, read leniently, so a herd file `herds`
/// calls invalid still counts.
fn prompt_files(dir: &Path, home: &Path, file: &Path) -> Result<Vec<PathBuf>> {
    let text = fs::read_to_string(file)?;
    let table: toml::Table = text.parse()?;
    let resolve = |t: &toml::Value| {
        t.get("prompt_file")
            .and_then(toml::Value::as_str)
            .map(|f| dir.join(super::expand_home(f, home)))
    };
    let lead = table.get("lead").and_then(resolve);
    let templates = table.get("template").and_then(toml::Value::as_table);
    let mut all: Vec<PathBuf> = templates
        .into_iter()
        .flat_map(|t| t.values())
        .filter_map(resolve)
        .collect();
    all.extend(lead);
    Ok(all)
}

/// The files and folders written new, to undo when a later write fails.
#[derive(Default)]
pub struct NewFiles {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl NewFiles {
    /// Writes `text` as a new file at `path`, making any missing folder.
    pub fn new_file(&mut self, path: &Path, text: &str) -> Result<()> {
        if let Some(dir) = path.parent() {
            let missing: Vec<&Path> = dir
                .ancestors()
                .take_while(|dir| fs::symlink_metadata(dir).is_err())
                .collect();
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
            self.dirs
                .extend(missing.into_iter().rev().map(Path::to_path_buf));
        }
        write_new(path, text)?;
        self.files.push(path.to_path_buf());
        Ok(())
    }

    pub fn undo(&self) {
        for file in &self.files {
            let _ = fs::remove_file(file);
        }
        for dir in self.dirs.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// Writes `text` to a new file at `path`, leaving no file behind on failure.
fn write_new(path: &Path, text: &str) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    if let Err(e) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(e).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

/// Replaces `file`, or a symlink's target, with `text` through a temp file
/// and a rename, keeping its permissions.
fn replace(file: &Path, text: &str) -> Result<()> {
    // Renaming over a symlink would replace it, so write its target.
    let file = fs::canonicalize(file).with_context(|| format!("read {}", file.display()))?;
    let written = || format!("write {}", file.display());
    let dir = file.parent().context("file has no directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(written)?;
    temp.write_all(text.as_bytes()).with_context(written)?;
    let permissions = fs::metadata(&file).with_context(written)?.permissions();
    temp.as_file()
        .set_permissions(permissions)
        .with_context(written)?;
    crate::replace::persist(temp.into_temp_path(), &file).with_context(written)
}

/// Waits for the lock on `file`'s hidden `.<name>.lock` beside it.
fn lock_beside(file: &Path, bound: Duration) -> Result<Lock> {
    let name = file.file_name().context("file has no name")?;
    let lock = file.with_file_name(format!(".{}.lock", name.to_string_lossy()));
    wait_for(&lock, bound)
}

fn wait_for(path: &Path, bound: Duration) -> Result<Lock> {
    let opened = crate::lock::open(path).with_context(|| format!("open {}", path.display()))?;
    Lock::wait(opened, bound).with_context(|| format!("lock {}", path.display()))
}

/// `herd`'s file in `dir`; fails for a name that can't be a herd's.
fn file_of(dir: &Path, herd: &str) -> Result<PathBuf> {
    if !super::is_name(herd) {
        bail!("{herd:?} is not a herd name");
    }
    Ok(dir.join(format!("{herd}.toml")))
}

/// The `*.toml` files in `dir` by herd name, skipping hidden ones; none if `dir` is missing.
fn herd_files(dir: &Path) -> Result<Vec<PathBuf>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_of_one_herd_waits_for_an_update_of_another_and_reads_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let herds = std::sync::Arc::new(FileHerds::new(dir.path()));
        let folder = dir.path().join("herds");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.toml"), "a\n").unwrap();
        fs::write(folder.join("b.toml"), "b\n").unwrap();
        let (inside, entered) = std::sync::mpsc::channel();

        let writing_a = {
            let herds = herds.clone();
            std::thread::spawn(move || {
                herds.update(
                    "a",
                    Box::new(move |_, _| {
                        inside.send(()).unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        Ok(Some("a, default\n".into()))
                    }),
                )
            })
        };
        entered.recv().unwrap();
        let mut seen = String::new();
        herds
            .update(
                "b",
                Box::new(|_, file| {
                    seen = fs::read_to_string(file.with_file_name("a.toml"))?;
                    Ok(None)
                }),
            )
            .unwrap();

        assert!(writing_a.join().unwrap().unwrap());
        assert_eq!(seen, "a, default\n");
    }

    #[cfg(windows)]
    #[test]
    fn an_update_waits_out_a_brief_reader_of_the_herd_file() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let file = dir.path().join("herds/h.toml");
        fs::create_dir(file.parent().unwrap()).unwrap();
        fs::write(&file, "before\n").unwrap();

        let updated = crate::replace::while_briefly_read(&file, || {
            herds.update("h", Box::new(|_, _| Ok(Some("after\n".into()))))
        });

        assert!(updated.unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "after\n");
    }

    #[test]
    fn a_prompt_update_waits_for_the_prompt_lock_and_reads_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let prompt = dir.path().join("herds/h-lead.md");
        fs::create_dir(prompt.parent().unwrap()).unwrap();
        fs::write(&prompt, "on main\n").unwrap();
        let held = herds.prompts_lock().unwrap();

        let updating = std::thread::spawn(move || {
            herds.update_prompt(
                Path::new("h-lead.md"),
                Box::new(|original, _| Ok(Some(format!("{original}appended\n")))),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        fs::write(&prompt, "edited by hand\n").unwrap();
        drop(held);

        assert!(updating.join().unwrap().unwrap());
        assert_eq!(
            fs::read_to_string(&prompt).unwrap(),
            "edited by hand\nappended\n"
        );
    }

    #[test]
    fn two_runs_in_one_second_back_up_under_names_every_platform_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let herds_dir = dir.path().join("herds");
        fs::create_dir(&herds_dir).unwrap();
        fs::write(herds_dir.join("h.toml"), "original\n").unwrap();
        let now = humantime::parse_rfc3339("2026-11-24T10:00:00Z").unwrap();

        for _run in 0..2 {
            herds
                .back_up(Backed::Definition("h"), &mut Backups::new(now))
                .unwrap();
        }

        let mut names: Vec<_> = fs::read_dir(&herds_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".bak-"))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "h.toml.bak-2026-11-24T10-00-00Z",
                "h.toml.bak-2026-11-24T10-00-00Z-1"
            ]
        );
        for name in names {
            assert_eq!(
                fs::read_to_string(herds_dir.join(name)).unwrap(),
                "original\n"
            );
        }
    }

    #[test]
    fn a_read_only_herd_file_backs_up_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let herds_dir = dir.path().join("herds");
        fs::create_dir(&herds_dir).unwrap();
        let original = herds_dir.join("h.toml");
        fs::write(&original, "original\n").unwrap();
        let writable = fs::metadata(&original).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&original, read_only).unwrap();
        let now = humantime::parse_rfc3339("2026-11-24T10:00:00Z").unwrap();

        herds
            .back_up(Backed::Definition("h"), &mut Backups::new(now))
            .unwrap();

        let backup = herds_dir.join("h.toml.bak-2026-11-24T10-00-00Z");
        assert!(fs::metadata(&backup).unwrap().permissions().readonly());
        // Windows won't delete a read-only file, so the temp dir couldn't clean up.
        fs::set_permissions(&original, writable.clone()).unwrap();
        fs::set_permissions(&backup, writable).unwrap();
    }

    #[test]
    fn removing_a_prompt_that_no_longer_reads_as_written_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let prompt = dir.path().join("herds/h-lead.md");
        fs::create_dir(prompt.parent().unwrap()).unwrap();
        herds
            .create_prompt(Path::new("h-lead.md"), "on trunk\n")
            .unwrap();
        fs::write(&prompt, "on trunk\nedited by hand\n").unwrap();

        let err = herds
            .remove_prompt(Path::new("h-lead.md"), "on trunk\n")
            .unwrap_err();

        assert!(err.to_string().contains("changed since written"), "{err}");
        assert!(prompt.exists());
        herds
            .remove_prompt(Path::new("h-lead.md"), "on trunk\nedited by hand\n")
            .unwrap();
        assert!(!prompt.exists());
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap();
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn removing_a_new_prompt_leaves_no_lock_named_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let herds_dir = dir.path().join("herds");
        fs::create_dir(&herds_dir).unwrap();
        fs::write(herds_dir.join("h.toml"), "on main\n").unwrap();
        herds
            .create_prompt(Path::new("h-grill.md"), "grill on trunk\n")
            .unwrap();

        herds
            .remove_prompt(Path::new("h-grill.md"), "grill on trunk\n")
            .unwrap();

        assert_eq!(names_in(&herds_dir), [".prompts.lock", "h.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn updating_a_symlinked_prompt_leaves_nothing_beside_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let herds = FileHerds::new(dir.path());
        let dotfiles = dir.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir(dir.path().join("herds")).unwrap();
        fs::write(dotfiles.join("lead.md"), "on main\n").unwrap();
        let prompt = dir.path().join("herds/h-lead.md");
        std::os::unix::fs::symlink(dotfiles.join("lead.md"), &prompt).unwrap();

        let updated = herds.update_prompt(
            Path::new("h-lead.md"),
            Box::new(|_, _| Ok(Some("on trunk\n".into()))),
        );

        assert!(updated.unwrap());
        assert_eq!(fs::read_to_string(&prompt).unwrap(), "on trunk\n");
        assert_eq!(names_in(&dotfiles), ["lead.md"]);
    }

    fn herds_with_a_prompt(dir: &Path) -> (FileHerds, PathBuf) {
        let herds = FileHerds::new(dir);
        fs::create_dir(dir.join("herds")).unwrap();
        let prompt = dir.join("herds").join("h-lead.md");
        fs::write(&prompt, "on main\n").unwrap();
        (herds, prompt)
    }

    fn update_and_remove_errors(herds: &FileHerds) -> (String, String) {
        let file = Path::new("h-lead.md");
        let updated = herds.update_prompt(file, Box::new(|_, _| Ok(Some("on trunk\n".into()))));
        let removed = herds.remove_prompt(file, "on main\n");
        (
            format!("{:#}", updated.unwrap_err()),
            format!("{:#}", removed.unwrap_err()),
        )
    }

    #[test]
    fn a_prompt_lock_that_cannot_open_names_the_prompt_first() {
        let dir = tempfile::tempdir().unwrap();
        let (herds, prompt) = herds_with_a_prompt(dir.path());
        let lock = prompt.with_file_name(".prompts.lock");
        fs::create_dir(&lock).unwrap();

        let (updated, removed) = update_and_remove_errors(&herds);

        let (prompt, open) = (prompt.display(), format!("open {}: ", lock.display()));
        assert!(
            updated.starts_with(&format!("write {prompt}: {open}")),
            "{updated}"
        );
        assert!(
            removed.starts_with(&format!("remove {prompt}: {open}")),
            "{removed}"
        );
    }

    #[test]
    fn creating_or_deleting_a_herd_waits_for_the_definitions_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut herds = FileHerds::new(dir.path());
        herds.lock_wait = std::time::Duration::from_millis(20);
        let created = herds
            .create("a", "repo = \"/r\"\n", &[], &|| Ok(()))
            .unwrap();
        let stored = herds.stored("a").unwrap().unwrap();
        let held = herds.definitions_lock().unwrap();

        let create = herds.create("b", "repo = \"/r\"\n", &[], &|| Ok(())).err();
        let delete = herds.delete(&stored).err();

        for refused in [create, delete] {
            let refused = format!("{:#}", refused.expect("went ahead without the lock"));
            assert!(refused.contains(".herds.lock"), "{refused}");
        }
        assert_eq!(herds.names().unwrap(), ["a"]);
        drop(held);
        created.undo();
        assert!(herds.names().unwrap().is_empty());
    }

    #[test]
    fn a_prompt_lock_held_too_long_names_the_prompt_first() {
        let dir = tempfile::tempdir().unwrap();
        let (mut herds, prompt) = herds_with_a_prompt(dir.path());
        herds.lock_wait = std::time::Duration::from_millis(20);
        let _held = herds.prompts_lock().unwrap();

        let (updated, removed) = update_and_remove_errors(&herds);

        let lock = prompt.with_file_name(".prompts.lock");
        let held = format!("lock {}: held past 20ms", lock.display());
        let prompt = prompt.display();
        assert!(
            updated.starts_with(&format!("write {prompt}: {held}")),
            "{updated}"
        );
        assert!(
            removed.starts_with(&format!("remove {prompt}: {held}")),
            "{removed}"
        );
    }
}
