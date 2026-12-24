//! Where an agent's handoff lives in loopherd's state dir: its own directory
//! `handoffs/<name>/`, holding `handoff.md` and, once read, `prev.md`.
//! Readers fall back to the flat `handoffs/<name>.md` older releases wrote.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};

use crate::authority::{Emptied, Handoffs, Moved, Step, Stored, move_all};
use crate::report::{open_plain, plain_file_to_read};

/// The handoffs in a state dir on this machine.
#[derive(Clone)]
pub struct FileHandoffs {
    state: PathBuf,
}

impl FileHandoffs {
    pub fn new(state: &Path) -> Self {
        FileHandoffs {
            state: state.to_path_buf(),
        }
    }
}

impl Handoffs for FileHandoffs {
    fn find(&self, name: &str) -> Option<PathBuf> {
        find(&self.state, name)
    }

    fn written_at(&self, handoff: &Path) -> Result<Option<SystemTime>> {
        match fs::metadata(handoff).and_then(|m| m.modified()) {
            Ok(written) => Ok(Some(written)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}'s modified time", handoff.display())),
        }
    }

    fn missing(&self, name: &str) -> String {
        missing(&self.state, name)
    }

    fn skipped(&self, name: &str) -> Option<String> {
        skipped(&self.state, name)
    }

    fn set_aside(&self, name: &str, handoff: &Path) -> Result<SetAside> {
        set_aside(&self.state, name, handoff)
    }

    fn restore(&self, prev: &Path, handoff: &Path) -> Result<()> {
        fs::rename(prev, handoff)
            .with_context(|| format!("move {} to {}", prev.display(), handoff.display()))
    }

    fn stored(&self, name: &str) -> Result<Vec<Stored>> {
        let mut stored = vec![];
        for file in files(&self.state, name) {
            stored.extend(Stored::at(&file)?);
        }
        Ok(stored)
    }

    fn delete(&self, stored: &Stored) -> Result<()> {
        stored.delete_file(&root(&self.state))
    }

    fn refuse_links(&self, names: &[String]) -> Result<()> {
        let dirs = names.iter().map(|name| dir(&self.state, name));
        for dir in std::iter::once(root(&self.state)).chain(dirs) {
            if dir.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                anyhow::bail!("refused: {} is a symlink", dir.display());
            }
        }
        Ok(())
    }

    fn remove_dir(&self, name: &str, dry_run: bool) -> Result<Emptied> {
        let dir = dir(&self.state, name);
        let Some(stored) = Stored::at(&dir)? else {
            return Ok(Emptied::Absent);
        };
        if !dry_run {
            match fs::remove_dir(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                    return Ok(Emptied::KeptNotEmpty(stored.to_string()));
                }
                removed => removed.with_context(|| format!("remove {stored}"))?,
            }
        }
        Ok(Emptied::Removed(stored.to_string()))
    }

    fn rename(&self, from: &str, to: &str, step: Step) -> Result<Vec<Moved>> {
        let state = &self.state;
        // Removes only an empty folder, which holds no handoff to keep.
        let _ = fs::remove_dir(dir(state, to));
        let pairs = [
            (dir(state, from), dir(state, to)),
            (flat(state, from), flat(state, to)),
            (flat_prev(state, from), flat_prev(state, to)),
        ];
        move_all(&pairs, step)
    }
}

/// The directory every agent's handoffs sit under.
pub fn root(state: &Path) -> PathBuf {
    state.join("handoffs")
}

/// `name`'s own directory under [`root`].
pub fn dir(state: &Path, name: &str) -> PathBuf {
    root(state).join(name)
}

/// Where `name` writes its handoff.
pub fn path(state: &Path, name: &str) -> PathBuf {
    dir(state, name).join("handoff.md")
}

/// Where `name`'s handoff goes once read, so no later restart reuses it.
pub fn prev(state: &Path, name: &str) -> PathBuf {
    dir(state, name).join("prev.md")
}

/// `name`'s handoff waiting to be read: [`path`] or the flat file an older
/// release wrote, the newer when both exist (a tie goes to [`path`]). A file
/// older than [`prev`] is one [`set_aside`] couldn't move, never the next handoff.
pub fn find(state: &Path, name: &str) -> Option<PathBuf> {
    let read = modified(&prev(state, name));
    newer(state, name, |at| read.is_none_or(|read| at >= read))
}

/// Why [`find`] gave nothing for `name`, naming a file it skipped as older
/// than [`prev`] and what to do about it.
fn missing(state: &Path, name: &str) -> String {
    skipped(state, name)
        .unwrap_or_else(|| format!("{name} has no handoff at {}", path(state, name).display()))
}

/// When [`find`] gives nothing because a file is older than [`prev`], says
/// so and how to get past it without resuming a stale handoff.
pub fn skipped(state: &Path, name: &str) -> Option<String> {
    if find(state, name).is_some() {
        return None;
    }
    let prev = prev(state, name);
    let read = modified(&prev)?;
    let file = newer(state, name, |at| at < read)?;
    // A rewrite goes to `path`, so only a flat file could outlive it and win once prev.md is gone.
    let flat = flat(state, name);
    let leftover = match modified(&flat) {
        Some(_) => format!("move {} out of handoffs/, then ", flat.display()),
        None => String::new(),
    };
    Some(format!(
        "{name}'s handoff {} is older than {}, which it resumed from; rewrite the handoff first, \
         and only if the rewrite is still older (the clock stepped back), {leftover}remove {}",
        file.display(),
        prev.display(),
        prev.display()
    ))
}

/// The newer of [`path`] and [`flat`] whose mtime passes `keep`.
fn newer(state: &Path, name: &str, keep: impl Fn(SystemTime) -> bool) -> Option<PathBuf> {
    let written = |p: &Path| modified(p).filter(|&at| keep(at));
    let (new, flat) = (path(state, name), flat(state, name));
    match (written(&new), written(&flat)) {
        (Some(n), Some(f)) if f > n => Some(flat),
        (Some(_), _) => Some(new),
        (None, Some(_)) => Some(flat),
        (None, None) => None,
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())?
        .modified()
        .ok()
}

/// A handoff moved to [`prev`] by [`set_aside`].
pub struct SetAside {
    pub prev: PathBuf,
    /// Why the other layout's older file couldn't be moved aside, if it couldn't.
    pub warning: Option<String>,
}

/// Moves `handoff`, as [`find`] gave it, to [`prev`]. The other layout's
/// file, if any, is older: it moves to the flat `<name>.prev.md`, replacing
/// any there, so it can't come back as the next handoff. That move only
/// warns on failure, so it can't fail a restart.
pub fn set_aside(state: &Path, name: &str, handoff: &Path) -> Result<SetAside> {
    let other = match handoff == path(state, name) {
        true => flat(state, name),
        false => path(state, name),
    };
    let aside = flat_prev(state, name);
    let warning = match fs::rename(&other, &aside) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Some(format!(
            "couldn't move the older {} to {}: {e}",
            other.display(),
            aside.display()
        )),
        _ => None,
    };
    let prev = prev(state, name);
    let dir = dir(state, name);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    fs::rename(handoff, &prev)
        .with_context(|| format!("move {} to {}", handoff.display(), prev.display()))?;
    Ok(SetAside { prev, warning })
}

/// Writes `text` as `name`'s handoff, replacing any there; returns its path.
/// Refuses a blank `text`, which would only bury a good handoff.
pub fn write(state: &Path, name: &str, text: &str) -> Result<PathBuf> {
    if text.trim().is_empty() {
        anyhow::bail!("the handoff is empty; nothing was written");
    }
    let dir = dir(state, name);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = path(state, name);
    refuse_link_at(&path)?;
    // Renamed into place, so a reader never sees half a handoff.
    let part = dir.join(".handoff.md.part");
    let mut file = open_plain(&part, OpenOptions::new().write(true))?;
    file.set_len(0)
        .and_then(|()| file.write_all(text.as_bytes()))
        .with_context(|| format!("write {}", part.display()))?;
    fs::rename(&part, &path)
        .with_context(|| format!("move {} to {}", part.display(), path.display()))?;
    Ok(path)
}

/// [`write`] for shepherd `name`, stamping its name in the first line; a
/// stamp already heading `text`, as in a handoff rewritten from its last
/// one, is replaced.
pub fn write_shepherds(state: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let body = match text.split_once('\n') {
        Some((first, rest)) if first.starts_with(SHEPHERD_STAMP) => rest.trim_start_matches('\n'),
        None if text.starts_with(SHEPHERD_STAMP) => "",
        _ => text,
    };
    if body.trim().is_empty() {
        anyhow::bail!("the handoff is empty; nothing was written");
    }
    write(state, name, &format!("{SHEPHERD_STAMP}{name}\n\n{body}"))
}

const SHEPHERD_STAMP: &str = "loopherd shepherd: ";

/// Refuses a link or other non-plain file at `path`, which a missing file passes.
fn refuse_link_at(path: &Path) -> Result<()> {
    match plain_file_to_read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("open {}", path.display())),
        Ok(_) => Ok(()),
    }
}

/// Every file `name`'s handoffs may sit in, the older flat ones included.
pub fn files(state: &Path, name: &str) -> [PathBuf; 4] {
    [
        path(state, name),
        prev(state, name),
        flat(state, name),
        flat_prev(state, name),
    ]
}

/// Where an older release wrote `name`'s handoff, which [`find`] still reads.
pub fn flat(state: &Path, name: &str) -> PathBuf {
    root(state).join(format!("{name}.md"))
}

fn flat_prev(state: &Path, name: &str) -> PathBuf {
    root(state).join(format!("{name}.prev.md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written_at(path: &Path, text: &str, at: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(humantime::parse_rfc3339(at).unwrap())
            .unwrap();
    }

    #[test]
    fn a_shepherds_handoff_goes_in_its_own_dir_under_a_line_naming_it() {
        let state = tempfile::tempdir().unwrap();

        let written = write_shepherds(state.path(), "shepherd-caelum", "## State\n").unwrap();

        assert_eq!(
            written,
            state.path().join("handoffs/shepherd-caelum/handoff.md")
        );
        assert_eq!(
            fs::read_to_string(&written).unwrap(),
            "loopherd shepherd: shepherd-caelum\n\n## State\n"
        );
    }

    #[test]
    fn a_shepherds_handoff_rewritten_from_its_last_keeps_one_stamp_of_its_own_name() {
        let state = tempfile::tempdir().unwrap();
        let last = "loopherd shepherd: shepherd-old\n\n## State\n";

        let written = write_shepherds(state.path(), "shepherd-caelum", last).unwrap();

        assert_eq!(
            fs::read_to_string(&written).unwrap(),
            "loopherd shepherd: shepherd-caelum\n\n## State\n"
        );
    }

    #[test]
    fn a_shepherds_handoff_of_only_a_stamp_is_empty_and_not_written() {
        let state = tempfile::tempdir().unwrap();

        for text in [
            "loopherd shepherd: shepherd\n\n",
            "loopherd shepherd: shepherd",
            " \n",
        ] {
            let err = write_shepherds(state.path(), "shepherd", text).unwrap_err();
            assert!(format!("{err}").contains("empty"), "{text:?}");
        }
        assert!(!path(state.path(), "shepherd").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_handoff_write_refuses_a_symlinked_part_file_and_writes_nothing_through_it() {
        let state = tempfile::tempdir().unwrap();
        let target = state.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        fs::create_dir_all(state.path().join("handoffs/lh-1")).unwrap();
        let part = state.path().join("handoffs/lh-1/.handoff.md.part");
        std::os::unix::fs::symlink(&target, &part).unwrap();

        let err = write(state.path(), "lh-1", "the next step").unwrap_err();

        assert!(
            format!("{err:#}").contains(&part.display().to_string()),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[cfg(unix)]
    #[test]
    fn a_handoff_write_refuses_a_symlinked_handoff_and_leaves_its_target_whole() {
        let state = tempfile::tempdir().unwrap();
        let target = state.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        fs::create_dir_all(state.path().join("handoffs/lh-1")).unwrap();
        let handoff = state.path().join("handoffs/lh-1/handoff.md");
        std::os::unix::fs::symlink(&target, &handoff).unwrap();

        let err = write(state.path(), "lh-1", "the next step").unwrap_err();

        assert!(
            format!("{err:#}").contains(&handoff.display().to_string()),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn a_handoff_write_refuses_a_hard_linked_part_file_and_leaves_it_whole() {
        let state = tempfile::tempdir().unwrap();
        let target = state.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        fs::create_dir_all(dir(state.path(), "lh-1")).unwrap();
        let part = dir(state.path(), "lh-1").join(".handoff.md.part");
        fs::hard_link(&target, &part).unwrap();

        let err = write(state.path(), "lh-1", "the next step").unwrap_err();

        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("{}: isn't a plain file", part.display())),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "the human's settings");
    }

    #[test]
    fn a_handoff_write_refuses_a_hard_linked_handoff_naming_it() {
        let state = tempfile::tempdir().unwrap();
        let target = state.path().join("settings.json");
        fs::write(&target, "the human's settings").unwrap();
        fs::create_dir_all(dir(state.path(), "lh-1")).unwrap();
        let handoff = path(state.path(), "lh-1");
        fs::hard_link(&target, &handoff).unwrap();

        let err = write(state.path(), "lh-1", "the next step").unwrap_err();

        let err = format!("{err:#}");
        assert!(
            err.contains(&format!("{}: isn't a plain file", handoff.display())),
            "{err}"
        );
    }

    #[test]
    fn a_handoff_is_found_in_either_layout_and_the_newer_wins_when_both_exist() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        let (new, flat) = (path(state, "lh-1"), state.join("handoffs/lh-1.md"));
        assert_eq!(find(state, "lh-1"), None);

        written_at(&flat, "flat", "2026-11-20T10:00:00Z");
        assert_eq!(find(state, "lh-1"), Some(flat.clone()));

        written_at(&new, "new", "2026-11-20T11:00:00Z");
        assert_eq!(find(state, "lh-1"), Some(new.clone()));

        written_at(&flat, "flat again", "2026-11-20T12:00:00Z");
        assert_eq!(find(state, "lh-1"), Some(flat));
    }

    #[test]
    fn a_flat_handoff_set_aside_lands_in_the_agents_own_dir() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        fs::create_dir_all(state.join("handoffs")).unwrap();
        fs::write(state.join("handoffs/lh-1.md"), "old").unwrap();

        let moved = set_aside(state, "lh-1", &find(state, "lh-1").unwrap())
            .unwrap()
            .prev;

        assert_eq!(moved, state.join("handoffs/lh-1/prev.md"));
        assert_eq!(fs::read_to_string(moved).unwrap(), "old");
        assert_eq!(find(state, "lh-1"), None);
    }

    #[test]
    fn a_flat_handoff_newer_than_the_new_layouts_is_used_and_neither_is_deleted() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        written_at(&path(state, "lh-1"), "stale", "2026-11-20T10:00:00Z");
        written_at(
            &state.join("handoffs/lh-1.md"),
            "fresh",
            "2026-11-20T11:00:00Z",
        );

        let moved = set_aside(state, "lh-1", &find(state, "lh-1").unwrap())
            .unwrap()
            .prev;

        assert_eq!(fs::read_to_string(moved).unwrap(), "fresh");
        let aside = state.join("handoffs/lh-1.prev.md");
        assert_eq!(fs::read_to_string(aside).unwrap(), "stale");
        assert_eq!(find(state, "lh-1"), None);
    }

    #[test]
    fn an_older_flat_handoff_beside_a_new_one_is_moved_aside_not_deleted() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        written_at(
            &state.join("handoffs/lh-1.md"),
            "stale",
            "2026-11-20T10:00:00Z",
        );
        written_at(&path(state, "lh-1"), "fresh", "2026-11-20T11:00:00Z");

        let moved = set_aside(state, "lh-1", &find(state, "lh-1").unwrap())
            .unwrap()
            .prev;

        assert_eq!(fs::read_to_string(moved).unwrap(), "fresh");
        let aside = state.join("handoffs/lh-1.prev.md");
        assert_eq!(fs::read_to_string(aside).unwrap(), "stale");
        assert_eq!(find(state, "lh-1"), None);
    }

    #[test]
    #[cfg(unix)]
    fn an_other_file_that_cant_move_aside_doesnt_fail_the_set_aside() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        written_at(
            &state.join("handoffs/lh-1.md"),
            "stale",
            "2026-11-20T10:00:00Z",
        );
        written_at(&path(state, "lh-1"), "fresh", "2026-11-20T11:00:00Z");
        fs::create_dir_all(state.join("handoffs/lh-1.prev.md/x")).unwrap();

        let aside = set_aside(state, "lh-1", &find(state, "lh-1").unwrap()).unwrap();

        assert_eq!(fs::read_to_string(aside.prev).unwrap(), "fresh");
        assert_eq!(
            fs::read_to_string(state.join("handoffs/lh-1.md")).unwrap(),
            "stale"
        );
        let warning = aside.warning.unwrap();
        assert!(
            warning.starts_with(&format!(
                "couldn't move the older {}",
                state.join("handoffs/lh-1.md").display()
            )),
            "{warning}"
        );
    }

    #[test]
    fn an_older_file_left_beside_a_resumed_handoff_never_replaces_its_prev() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        let flat = state.join("handoffs/lh-1.md");
        written_at(&flat, "stale", "2026-11-20T10:00:00Z");
        written_at(&path(state, "lh-1"), "fresh", "2026-11-20T11:00:00Z");
        fs::create_dir_all(state.join("handoffs/lh-1.prev.md/x")).unwrap();
        let resumed = set_aside(state, "lh-1", &find(state, "lh-1").unwrap()).unwrap();
        assert!(resumed.warning.is_some());

        assert_eq!(find(state, "lh-1"), None);
        assert_eq!(fs::read_to_string(&resumed.prev).unwrap(), "fresh");
        assert_eq!(fs::read_to_string(flat).unwrap(), "stale");
    }

    #[test]
    fn an_older_new_layout_file_left_beside_a_resumed_flat_handoff_never_replaces_its_prev() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        written_at(&path(state, "lh-1"), "stale", "2026-11-20T10:00:00Z");
        written_at(
            &state.join("handoffs/lh-1.md"),
            "fresh",
            "2026-11-20T11:00:00Z",
        );
        fs::create_dir_all(state.join("handoffs/lh-1.prev.md/x")).unwrap();
        let resumed = set_aside(state, "lh-1", &find(state, "lh-1").unwrap()).unwrap();
        assert!(resumed.warning.is_some());

        assert_eq!(find(state, "lh-1"), None);
        assert_eq!(fs::read_to_string(&resumed.prev).unwrap(), "fresh");
    }

    #[test]
    fn a_handoff_written_after_the_resumed_one_is_found() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        written_at(&prev(state, "lh-1"), "resumed", "2026-11-20T11:00:00Z");
        written_at(
            &state.join("handoffs/lh-1.md"),
            "next",
            "2026-11-20T12:00:00Z",
        );

        assert_eq!(find(state, "lh-1"), Some(state.join("handoffs/lh-1.md")));
    }

    #[test]
    fn a_handoff_skipped_as_older_than_prev_is_named_with_what_to_do() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        assert_eq!(
            missing(state, "lh-1"),
            format!("lh-1 has no handoff at {}", path(state, "lh-1").display())
        );
        written_at(&path(state, "lh-1"), "stale", "2026-11-20T10:00:00Z");
        written_at(
            &state.join("handoffs/lh-1.md"),
            "fresh",
            "2026-11-20T11:00:00Z",
        );
        fs::create_dir_all(state.join("handoffs/lh-1.prev.md/x")).unwrap();
        set_aside(state, "lh-1", &find(state, "lh-1").unwrap()).unwrap();

        assert_eq!(find(state, "lh-1"), None);
        assert_eq!(
            missing(state, "lh-1"),
            format!(
                "lh-1's handoff {} is older than {}, which it resumed from; rewrite the handoff first, \
                 and only if the rewrite is still older (the clock stepped back), remove {}",
                path(state, "lh-1").display(),
                prev(state, "lh-1").display(),
                prev(state, "lh-1").display()
            )
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_skipped_handoff_with_a_flat_leftover_says_to_move_it_before_removing_prev() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        let flat = state.join("handoffs/lh-1.md");
        written_at(&flat, "stale", "2026-11-20T10:00:00Z");
        written_at(&path(state, "lh-1"), "resumed", "2026-11-20T11:00:00Z");
        fs::create_dir_all(state.join("handoffs/lh-1.prev.md/x")).unwrap();
        set_aside(state, "lh-1", &find(state, "lh-1").unwrap()).unwrap();
        written_at(&path(state, "lh-1"), "rewrite", "2026-11-20T10:30:00Z");

        assert_eq!(find(state, "lh-1"), None);
        let why = missing(state, "lh-1");
        assert!(
            why.starts_with(&format!(
                "lh-1's handoff {} is older than",
                path(state, "lh-1").display()
            )),
            "{why}"
        );
        assert!(
            why.ends_with(&format!(
                "(the clock stepped back), move {} out of handoffs/, then remove {}",
                flat.display(),
                prev(state, "lh-1").display()
            )),
            "{why}"
        );
    }
}
