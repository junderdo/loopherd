//! The loopherd skill: a router, printed by `loopherd --skill` and installed by
//! `install-hook` as a Claude skill, and each role's core, read by `--section`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

pub const SKILL: &str = include_str!("skill.md");

/// The `## <name>` section, matched case-insensitively, up to the next `## `.
pub fn section(name: &str) -> Option<&'static str> {
    let starts = section_starts(SKILL);
    let i = starts
        .iter()
        .position(|&(_, title)| title.eq_ignore_ascii_case(name))?;
    let end = starts.get(i + 1).map_or(SKILL.len(), |&(at, _)| at);
    Some(&SKILL[starts[i].0..end])
}

const CORES: [&str; 3] = ["shepherd", "lead", "groom"];

/// The skill up to its first role core: what plain `--skill` prints and
/// `install-hook` installs as SKILL.md. The cores are read with `section`.
pub fn router() -> &'static str {
    let end = section_starts(SKILL)
        .into_iter()
        .find(|(_, title)| CORES.iter().any(|core| title.eq_ignore_ascii_case(core)))
        .map_or(SKILL.len(), |(at, _)| at);
    &SKILL[..end]
}

/// Each section's name, lowercased, as `section` takes it.
pub fn section_names() -> Vec<String> {
    section_starts(SKILL)
        .into_iter()
        .map(|(_, title)| title.to_lowercase())
        .collect()
}

fn section_starts(text: &str) -> Vec<(usize, &str)> {
    let mut at = 0;
    let mut fenced = false;
    let mut starts = Vec::new();
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if let Some(title) = line.strip_prefix("## ").filter(|_| !fenced) {
            starts.push((at, title.trim_end()));
        }
        at += line.len();
    }
    starts
}

/// Where `install-hook` puts the skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// `<dir>/loopherd/SKILL.md`, written in place: `--skills-dir`.
    Direct(PathBuf),
    /// The skill in `<real>/loopherd`, and `<link>/loopherd` a relative
    /// symlink to it, the way the `skills` CLI installs a skill.
    Linked { real: PathBuf, link: PathBuf },
}

impl Layout {
    /// `--skills-dir` wins; `--settings` keeps both dirs in its file's directory,
    /// unless that is the claude dir; otherwise `$HOME/.agents/skills` linked from
    /// `<claude dir>/skills`. `None` when that needs a `HOME` that isn't set.
    pub fn resolve(
        skills_dir: Option<PathBuf>,
        settings: Option<&Path>,
        home: Option<PathBuf>,
        claude_dir: Option<PathBuf>,
    ) -> Result<Option<Layout>> {
        if let Some(dir) = skills_dir {
            return Ok(Some(Layout::Direct(dir)));
        }
        if let Some(settings) = settings {
            let settings = std::path::absolute(settings)
                .with_context(|| format!("resolve {}", settings.display()))?;
            let dir = settings.parent().expect("a file has a parent");
            if claude_dir
                .as_deref()
                .is_none_or(|claude| !same_dir(dir, claude))
            {
                return Ok(Some(Layout::Linked {
                    real: dir.join(".agents/skills"),
                    link: dir.join("skills"),
                }));
            }
        }
        Ok(home.zip(claude_dir).map(|(home, claude)| Layout::Linked {
            real: home.join(".agents/skills"),
            link: claude.join("skills"),
        }))
    }

    /// The skill file loopherd writes.
    pub fn skill(&self) -> PathBuf {
        match self {
            Layout::Direct(dir) | Layout::Linked { real: dir, .. } => path(dir),
        }
    }
}

/// What sits at `<link dir>/loopherd`.
#[derive(Debug, PartialEq, Eq)]
pub enum Link {
    Ours,
    Missing,
    /// A real directory holding only loopherd's SKILL.md, from before the symlinked layout.
    OldCopy,
    /// Anything else: the human's, never touched.
    Foreign(String),
}

/// Classifies `<link dir>/loopherd` against `<real dir>/loopherd`.
pub fn link_state(real: &Path, link: &Path) -> Link {
    let (real, link) = (real.join(NAME), link.join(NAME));
    let meta = match fs::symlink_metadata(&link) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Link::Missing,
        Err(e) => return Link::Foreign(format!("can't be read: {e}")),
    };
    if meta.is_symlink() {
        let target = fs::read_link(&link).unwrap_or_default();
        let same = match (fs::canonicalize(&link), fs::canonicalize(&real)) {
            (Ok(a), Ok(b)) => a == b,
            // The skill is gone, so judge the link by the target install-hook writes.
            _ if fs::symlink_metadata(&real).is_err() => {
                targets(&target, link.parent().unwrap(), &real)
            }
            _ => false,
        };
        return match same {
            true => Link::Ours,
            false => Link::Foreign(format!("points to {}", target.display())),
        };
    }
    if !meta.is_dir() {
        return Link::Foreign("isn't a directory or symlink".into());
    }
    match holds_only_our_skill(&link) {
        true => Link::OldCopy,
        false => Link::Foreign("holds files that aren't loopherd's SKILL.md".into()),
    }
}

/// Whether `target`, read from a link in `dir`, is what `place_link` writes
/// for `real`: a relative path on Unix, the junction's absolute one on Windows.
fn targets(target: &Path, dir: &Path, real: &Path) -> bool {
    #[cfg(unix)]
    return target == relative(&resolved(dir), &resolved(real));
    #[cfg(windows)]
    {
        let _ = dir;
        resolved(target) == resolved(real)
    }
}

/// What `install` and `remove` did.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The skill file was written, or removed.
    pub skill: bool,
    /// The link was made, replaced or removed.
    pub link: bool,
    /// Why `<link dir>/loopherd` was left alone.
    pub left_alone: Option<String>,
}

pub fn install(layout: &Layout) -> Result<Outcome> {
    let (real, link) = match layout {
        Layout::Direct(dir) => return Ok(direct(write(dir)?)),
        Layout::Linked { real, link } => (real, link),
    };
    refuse_a_symlinked_skill_dir(real)?;
    fs::create_dir_all(link).with_context(|| format!("create {}", link.display()))?;
    // Concurrent installs would each see the other's half-made link.
    let (lock, file) = skill_lock(link);
    let _lock = file
        .and_then(|file| crate::lock::Lock::wait(file, crate::lock::BRIEF))
        .with_context(|| format!("lock {}", lock.display()))?;
    sweep_leftovers(link);
    let mut outcome = direct(write(real)?);
    match link_state(real, link) {
        Link::Ours => {}
        Link::Foreign(why) => outcome.left_alone = Some(why),
        state => outcome.link = place_link(real, link, state)?,
    }
    Ok(outcome)
}

/// The file installs into `link` lock, opened: the dir itself on Unix, as
/// older releases lock it, and a file beside it on Windows, which can't lock a dir.
fn skill_lock(link: &Path) -> (PathBuf, std::io::Result<fs::File>) {
    #[cfg(unix)]
    return (link.to_path_buf(), fs::File::open(link));
    #[cfg(windows)]
    {
        let lock = link.with_file_name(".loopherd-skill.lock");
        let file = crate::lock::open(&lock);
        (lock, file)
    }
}

/// Links `<link>/loopherd` to the skill in place of a `Missing` or `OldCopy`
/// `state`. Returns whether it made the link: a writer outside the lock may
/// have made ours first.
fn place_link(real: &Path, link: &Path, state: Link) -> Result<bool> {
    let at = link.join(NAME);
    // The kernel resolves a relative link from its physical dir, so both sides
    // must be free of symlinks.
    let (from, to) = (canonical(link)?, canonical(&real.join(NAME))?);
    let target = relative(&from, &to);
    let placed = match state {
        Link::OldCopy => replace_old_copy(&target, &at, exchange, |from, to| fs::rename(from, to)),
        _ => crate::platform::link_dir(&target, &at)
            .with_context(|| format!("link {}", at.display())),
    };
    match placed {
        Ok(()) => Ok(true),
        Err(_) if link_state(real, link) == Link::Ours => Ok(false),
        Err(e) => Err(e),
    }
}

/// Makes the link under a temp name and swaps it for the old copy with
/// `exchange`, so `at` exists throughout; if that fails, the copy is moved aside
/// first.
fn replace_old_copy(
    target: &Path,
    at: &Path,
    exchange: impl Fn(&Path, &Path) -> std::io::Result<()>,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let tmp = at.with_file_name(format!(".{NAME}.{}.tmp", unique()));
    crate::platform::link_dir(target, &tmp).with_context(|| format!("link {}", tmp.display()))?;
    let exchanged = exchange(&tmp, at).is_ok();
    // A filesystem can report an error for an exchange it made; the renames
    // would then undo it.
    if exchanged || fs::symlink_metadata(&tmp).is_ok_and(|m| m.is_dir()) {
        remove_old_copy(&tmp);
        return Ok(());
    }
    let aside = at.with_file_name(format!(".{NAME}.{}.old", unique()));
    let swapped = swap_by_renames(&tmp, at, &aside, rename);
    let _ = crate::platform::remove_dir_link(&tmp);
    swapped?;
    remove_old_copy(&aside);
    Ok(())
}

/// Atomically swaps the entries at `a` and `b`.
#[cfg(target_os = "linux")]
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c =
        |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let (a, b) = (c(a)?, c(b)?);
    // The raw syscall, because the musl Rust bundles has no renameat2 wrapper.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    match done {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "linux"))]
fn exchange(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Moves `at` to `aside`, then `tmp` to `at`, putting `at` back if that fails.
fn swap_by_renames(
    tmp: &Path,
    at: &Path,
    aside: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    rename(at, aside).with_context(|| format!("move {} aside", at.display()))?;
    let Err(e) = rename(tmp, at) else {
        return Ok(());
    };
    match rename(aside, at) {
        Ok(()) => Err(e).with_context(|| format!("link {}", at.display())),
        Err(back) => Err(e).with_context(|| {
            format!(
                "link {}, and putting the old copy back failed ({back}), so it is left at {}",
                at.display(),
                aside.display()
            )
        }),
    }
}

fn remove_old_copy(dir: &Path) {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let _ = fs::remove_file(dir.join("SKILL.md"));
    let _ = fs::remove_dir(dir);
}

/// Removes what a crashed `replace_old_copy` left in `link`: symlinks and old
/// copies, under either name, the copies holding at most loopherd's SKILL.md.
/// Call it under the lock.
fn sweep_leftovers(link: &Path) {
    let Ok(entries) = fs::read_dir(link) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        if !entry.file_name().to_str().is_some_and(is_swap_name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_symlink() {
            let _ = crate::platform::remove_dir_link(&path);
        } else if meta.is_dir() {
            if holds_only_our_skill(&path) {
                let _ = fs::remove_file(path.join("SKILL.md"));
            }
            let _ = fs::remove_dir(&path);
        }
    }
}

/// A `.loopherd.<pid>-<n>.tmp` or `.old` name, as `replace_old_copy` picks
/// with `unique()`.
fn is_swap_name(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix(&format!(".{NAME}."))
        .and_then(|rest| rest.strip_suffix(".tmp").or(rest.strip_suffix(".old")))
    else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    middle
        .split_once('-')
        .is_some_and(|(pid, n)| digits(pid) && digits(n))
}

pub fn uninstall(layout: &Layout) -> Result<Outcome> {
    let (real, link) = match layout {
        Layout::Direct(dir) => return Ok(direct(remove(dir)?)),
        Layout::Linked { real, link } => (real, link),
    };
    refuse_a_symlinked_skill_dir(real)?;
    refuse_a_directory_at_our_names(real)?;
    let at = link.join(NAME);
    let mut outcome = direct(false);
    match link_state(real, link) {
        Link::Ours => {
            crate::platform::remove_dir_link(&at)
                .with_context(|| format!("remove {}", at.display()))?;
            outcome.link = true;
        }
        Link::OldCopy => outcome.link = remove(link)?,
        Link::Missing => {}
        Link::Foreign(why) => outcome.left_alone = Some(why),
    }
    outcome.skill = remove(real)?;
    Ok(outcome)
}

/// `<real>/loopherd` as a symlink is the human's; writing or deleting through it
/// would change whatever it points to.
fn refuse_a_symlinked_skill_dir(real: &Path) -> Result<()> {
    let dir = real.join(NAME);
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_symlink()) {
        anyhow::bail!(
            "{} is a symlink, so loopherd won't write or delete through it; move it aside and rerun",
            dir.display()
        );
    }
    Ok(())
}

/// A name no other install, in this process or another, picks.
fn unique() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

/// `path` with its longest existing prefix canonicalized, so it compares
/// equal to the same place reached through symlinks even if its end is missing.
fn resolved(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut base = path.as_path();
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(base) {
            return rest.iter().rev().fold(canonical, |p, name| p.join(name));
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                base = parent;
            }
            _ => return path,
        }
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    resolved(a) == resolved(b)
}

fn canonical(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))
}

fn direct(skill: bool) -> Outcome {
    Outcome {
        skill,
        link: false,
        left_alone: None,
    }
}

const NAME: &str = "loopherd";

fn holds_only_our_skill(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let names: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    names == ["SKILL.md"]
        && fs::symlink_metadata(dir.join("SKILL.md")).is_ok_and(|m| m.is_file())
        && fs::read_to_string(dir.join("SKILL.md"))
            .is_ok_and(|text| text.starts_with("---\nname: loopherd\n"))
}

/// `to` relative to the directory `from`, both absolute, by their components.
fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    std::iter::repeat_n(Component::ParentDir, from.len() - common)
        .chain(to[common..].iter().copied())
        .collect()
}

/// Where the skill goes under a skills directory.
pub fn path(skills_dir: &Path) -> PathBuf {
    skills_dir.join(NAME).join("SKILL.md")
}

/// Writes the skill and its references, overwriting what's there and
/// deleting retired references. Returns whether anything changed.
fn write(skills_dir: &Path) -> Result<bool> {
    let skill = write_file(&path(skills_dir), router())?;
    let references = write_references(&references_dir(skills_dir))?;
    Ok(skill || references)
}

fn write_file(path: &Path, text: &str) -> Result<bool> {
    match fs::read(path) {
        Ok(bytes) if bytes == text.as_bytes() => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    }
    let dir = path.parent().expect("a file sits in a directory");
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let name = path
        .file_name()
        .expect("a file has a name")
        .to_string_lossy();
    // A rename replaces a symlinked file rather than writing through to its target.
    let tmp = dir.join(format!(".{name}.{}.tmp", unique()));
    fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))?;
    Ok(true)
}

fn write_references(dir: &Path) -> Result<bool> {
    let mut changed = false;
    // Writing into a symlinked dir would change whatever it points to.
    if fs::symlink_metadata(dir).is_ok_and(|m| !m.is_dir()) {
        fs::remove_file(dir).with_context(|| format!("remove {}", dir.display()))?;
        changed = true;
    }
    for reference in &crate::references::ALL {
        changed |= write_file(&dir.join(reference.file_name()), &reference.text())?;
    }
    for name in crate::references::RETIRED {
        changed |= remove_if_present(&dir.join(name))?;
    }
    Ok(changed)
}

/// Removes a file, returning whether it was there.
fn remove_if_present(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// The references under `skill_dir` that are missing, differ from this
/// binary's, or were retired, by file name. Files loopherd never shipped
/// are the human's and don't count.
pub fn stale_references(skill_dir: &Path) -> Vec<String> {
    let dir = skill_dir.join(REFERENCES);
    let mut stale: Vec<String> = crate::references::ALL
        .iter()
        .filter(|r| {
            fs::read(dir.join(r.file_name())).map_or(true, |bytes| bytes != r.text().as_bytes())
        })
        .map(|r| r.file_name())
        .collect();
    stale.extend(
        crate::references::RETIRED
            .iter()
            .filter(|name| fs::symlink_metadata(dir.join(name)).is_ok())
            .map(|name| name.to_string()),
    );
    stale
}

const REFERENCES: &str = "references";

fn references_dir(skills_dir: &Path) -> PathBuf {
    skills_dir.join(NAME).join(REFERENCES)
}

/// Deletes the skill, the references loopherd ships or retired, and each
/// directory that leaves empty. Returns whether any of them was there.
fn remove(skills_dir: &Path) -> Result<bool> {
    refuse_a_directory_at_our_names(skills_dir)?;
    let references = references_dir(skills_dir);
    let mut had_references = false;
    if fs::symlink_metadata(&references).is_ok_and(|m| m.is_dir()) {
        for name in our_reference_names() {
            had_references |= remove_if_present(&references.join(name))?;
        }
        let _ = fs::remove_dir(&references);
    }
    let path = path(skills_dir);
    let had_skill = remove_if_present(&path)?;
    // Fails while the user keeps their own files there, which is the point.
    let _ = fs::remove_dir(path.parent().expect("the skill sits in a directory"));
    Ok(had_skill || had_references)
}

fn our_reference_names() -> impl Iterator<Item = String> {
    crate::references::ALL
        .iter()
        .map(|r| r.file_name())
        .chain(crate::references::RETIRED.iter().map(|n| n.to_string()))
}

/// Checked before anything is deleted, so a removal that would fail partway
/// leaves the install whole.
fn refuse_a_directory_at_our_names(skills_dir: &Path) -> Result<()> {
    let references = references_dir(skills_dir);
    let ours = our_reference_names()
        .map(|name| references.join(name))
        .chain([path(skills_dir)]);
    for at in ours {
        if fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
            anyhow::bail!(
                "{} is a directory, so loopherd won't remove it or anything else; move it aside and rerun",
                at.display()
            );
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::report::Kind;
    use clap::ValueEnum;

    fn frontmatter() -> Vec<&'static str> {
        let rest = SKILL.strip_prefix("---\n").expect("opens with frontmatter");
        let (front, _) = rest.split_once("\n---\n").expect("frontmatter closes");
        front.lines().collect()
    }

    #[test]
    fn opens_with_name_and_description_frontmatter() {
        let front = frontmatter();
        assert!(front.contains(&"name: loopherd"), "{front:?}");
        assert!(
            front.iter().any(|l| l.starts_with("description: ")),
            "{front:?}"
        );
    }

    #[test]
    fn a_fenced_heading_starts_no_section() {
        let text = "## One\n```markdown\n## State\n```\n## Two\n";
        let titles: Vec<&str> = section_starts(text).into_iter().map(|(_, t)| t).collect();
        assert_eq!(titles, ["One", "Two"]);
    }

    #[test]
    fn has_a_core_section_for_each_role() {
        let headings: Vec<&str> = SKILL.lines().filter(|l| l.starts_with("## ")).collect();
        for core in ["## Shepherd", "## Lead", "## Groom"] {
            assert!(headings.contains(&core), "{headings:?}");
        }
    }

    #[test]
    fn the_router_opens_the_skill_and_names_each_core_and_how_to_read_it() {
        let router = router();
        assert!(SKILL.starts_with(router));
        assert!(router.starts_with("---\nname: loopherd\n"), "{router}");
        for role in CORES {
            let command = format!("`loopherd --skill --section {role}`");
            assert!(router.contains(&command), "the router misses {command}");
            let heading = format!("\n## {}", capitalized(role));
            assert!(!router.contains(&heading), "the router holds {heading}");
        }
    }

    fn capitalized(word: &str) -> String {
        word[..1].to_uppercase() + &word[1..]
    }

    /// Topics holding detail moved out of the cores (D269, D314).
    const DETAIL_TOPICS: [&str; 9] = [
        "task-life",
        "handoffs",
        "revive",
        "notifying",
        "merge-guard",
        "commands",
        "lead-review",
        "lead-sandbox",
        "lead-watch",
    ];

    /// The skill followed by every detail topic: the whole of the guidance
    /// the cores carry or send their reader to.
    pub(crate) fn corpus() -> String {
        DETAIL_TOPICS
            .iter()
            .map(|topic| crate::references::find(topic).expect(topic).text())
            .fold(SKILL.to_owned(), |all, text| all + "\n" + &text)
    }

    #[test]
    fn the_router_and_cores_fit_their_budgets() {
        let budgets = [
            ("router", router(), 3 * 1024),
            ("shepherd", super::section("shepherd").unwrap(), 12 * 1024),
            ("lead", super::section("lead").unwrap(), 12 * 1024),
            ("groom", super::section("groom").unwrap(), 4 * 1024),
        ];
        for (name, text, budget) in budgets {
            assert!(
                text.len() <= budget,
                "{name} is {} bytes, over its {budget}",
                text.len()
            );
        }
    }

    #[test]
    fn the_shepherd_and_lead_cores_point_to_herdrs_skill_and_the_references() {
        let pointer = "Read `herdr --skill` before controlling herdr; plain `loopherd --skill` lists the references.";
        for role in ["shepherd", "lead"] {
            let core = super::section(role).unwrap();
            let core = core.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(core.contains(pointer), "the {role} core misses {pointer:?}");
        }
        assert!(router().contains("\n## References\n"));
    }

    #[test]
    fn the_lead_core_leans_on_no_shepherd_section_but_the_handoff_outline() {
        let lead = super::section("lead").unwrap();
        for leaning in [
            "Shepherd section",
            "see Handoffs",
            "as Handoffs allows",
            "see Triage",
            "see After merge",
        ] {
            assert!(!lead.contains(leaning), "the lead core says {leaning:?}");
        }
        let lead = lead.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            lead.contains(
                "the outline in `loopherd docs handoffs` (`## State`, `## Next steps`, `## Gotchas`)"
            ),
            "{lead}"
        );
        let handoffs = topic("handoffs");
        assert!(
            handoffs.contains("```markdown ## State What's done"),
            "{handoffs}"
        );
        for line in [
            "wait for its `finished` line, then `loopherd restart <name>`",
            "never `loopherd spawn … --prompt-file`",
            "`<member> failed rate_limit`",
            "`loopherd docs lead-review`",
            "`loopherd docs lead-watch`",
        ] {
            assert!(lead.contains(line), "the lead core misses {line:?}");
        }
        let review = topic("lead-review");
        for line in [
            "the `reviewer` agent type, else `loopherd-reviewer`",
            "no loopherd or mutating herdr commands",
            "`review-<round>-<axis>.md`",
            "hunt for safety gaps",
            "severity (blocking, minor or nit), failure scenario and file:line",
        ] {
            assert!(review.contains(line), "lead-review misses {line:?}");
        }
        let watch = topic("lead-watch");
        for line in [
            "`<herd> failing source",
            "`<herd> recovered <what>`",
            "`<herd> lead saturated waiting on lead: <n>, oldest <m>m`",
            "`in review` (slot-holding, not attended)",
            "verify the ones you haven't, and merge or chase the rest",
        ] {
            assert!(watch.contains(line), "lead-watch misses {line:?}");
        }
        assert!(
            !watch.contains("close those out before anything else"),
            "lead-watch still asks the lead to close out `in review` members it may not merge"
        );
    }

    /// A detail topic's text with its whitespace collapsed.
    fn topic(name: &str) -> String {
        let text = crate::references::find(name).expect(name).text();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn the_shepherd_has_a_setting_up_a_project_section() {
        let section = SKILL
            .split_once("\n### Setting up a project\n")
            .map(|(_, rest)| rest.split_once("\n#").map_or(rest, |(s, _)| s))
            .expect("a Setting up a project section")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for step in [
            "loopherd init",
            "loopherd herds",
            "loopherd feed <herd> --dry-run",
            "read, claim, escalate a question and close the task",
            "review and commit",
            "trust dialog",
            "loopherd lead <herd>",
        ] {
            assert!(section.contains(step), "the section misses {step:?}");
        }
    }

    fn section(start: &str, end: &str) -> String {
        let corpus = corpus();
        let (_, rest) = corpus.split_once(start).expect("section start");
        let (body, _) = rest.split_once(end).expect("section end");
        body.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn the_leads_restart_and_wake_advice_reads_its_section_and_recent_reports() {
        let lead = super::section("lead").unwrap();
        let bullet = |name: &str| {
            let start = lead.find(&format!("- **{name}**")).unwrap();
            let rest = &lead[start + 2..];
            rest[..rest.find("\n- **").unwrap_or(rest.len())].replace("\n  ", " ")
        };
        for name in ["After a restart", "On each wake"] {
            let advice = bullet(name);
            assert!(advice.contains("`loopherd status`"), "{advice}");
            assert!(
                advice.contains("`loopherd reports --all --tail 40`"),
                "{advice}"
            );
            assert!(
                advice.contains("`loopherd --skill --section lead`"),
                "{advice}"
            );
        }
    }

    #[test]
    fn a_lead_hands_the_wait_gate_and_merge_to_land() {
        let lead = super::section("lead")
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let verify =
            &lead[lead.find("4. **Verify**").unwrap()..lead.find("5. **After merge**").unwrap()];
        assert!(
            verify.contains("`loopherd land <n> <full head sha>`"),
            "{verify}"
        );
        let ask = &lead[lead.find("- **Asking to merge.**").unwrap()..];
        let ask = &ask[..ask[2..].find("- **").unwrap() + 2];
        assert!(ask.contains("`loopherd land`"), "{ask}");

        let review = topic("lead-review");
        assert!(
            review.contains("`loopherd land <n> <full head sha>`"),
            "{review}"
        );
        for wake in [
            "a failed check or workflow run, a failed gate, or a conflict",
            "A moved head",
            "A closed PR",
            "Another machine's PR",
            "a base that kept moving",
            "a base changed to another branch",
            "checks that went pending again",
            "a gate interrupted",
            "GitHub or the base's tip unreadable",
            "checks unfinished after 6h",
            "workflow runs cancelled before any check started",
            "a gate your broker refused to run",
            "no broker to take the gate or the merge question",
            "a land that couldn't start",
            "a failed merge",
            "A question your broker refused to file",
            "sets no `[lead] gate`",
            "the herd has no `merged` check or the PR is from no member's branch. \
             Run the after-merge steps",
            "wait for the first's report",
            "On Windows land always refuses",
        ] {
            assert!(review.contains(wake), "lead-review misses {wake:?}");
        }
        for waiting in ["background task", "act on its completion"] {
            assert!(
                !review.contains(waiting),
                "lead-review still has {waiting:?}"
            );
        }
    }

    /// The two merges a lead runs or asks for without `loopherd land`, which
    /// picks the method itself (D270).
    #[test]
    fn a_leads_by_hand_merge_uses_the_herds_merge_method() {
        let lead = super::section("lead")
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let review = topic("lead-review");
        for (text, item) in [
            (&lead, "- **Asking to merge.**"),
            (&review, "- **No gate:**"),
        ] {
            let item = &text[text.find(item).expect(item)..];
            let item = &item[..item[2..].find("- **").unwrap() + 2];
            assert!(item.contains("gh pr merge <n> --squash "), "{item}");
            assert!(
                item.contains("`--merge` for `--squash` if your herd declines `squash-merge`"),
                "{item}"
            );
        }
    }

    #[test]
    fn the_shepherds_wake_step_reads_recent_reports_not_the_whole_day() {
        let step = section("3. **On wake,**", "| Line | Means |");
        for text in [
            "`loopherd reports --all --tail 40`",
            "`--since <time>`",
            "plain `--all`",
            "`--all <name>` for one member",
        ] {
            assert!(step.contains(text), "missing {text}: {step}");
        }
    }

    #[test]
    fn the_lead_section_carries_the_task_life_a_restarted_lead_needs() {
        let lead = super::section("lead")
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for step in [
            "**Task life:**",
            "`loopherd feed <herd> --dry-run`",
            "read-only reviewer subagent",
            "`loopherd docs lead-review`, read before each review",
            "`gh pr view <n> --json state`",
            "close out the task in the tracker",
            "`git worktree remove --force`",
            "`$XDG_STATE_HOME/loopherd/handoffs/<your name>/handoff.md`",
            "`## State`",
            "current review file",
        ] {
            assert!(lead.contains(step), "missing {step}:\n{lead}");
        }
        let review = topic("lead-review");
        for step in [
            "`<scratch>/pr<n>/review-<round>.md`",
            "`pass <head sha>: <m> minor, <k> nit`",
            "`fail <head sha>: <b> blocking, <m> minor, <k> nit`",
            "`gh pr comment <n> --body-file <scratch>/pr<n>/review-<round>-blocking.md`",
            "until the PR merges or closes",
            "`review-<round - 1>.md`",
            "`git diff <its head sha>..<new head>`",
            "later rounds pass `model: sonnet`",
            "`loopherd gate <full head sha>`",
        ] {
            assert!(
                review.contains(step),
                "lead-review misses {step}:\n{review}"
            );
        }
    }

    #[test]
    fn reviewers_write_findings_to_a_file_forwarded_as_a_pr_comment() {
        let verify = section("4. **Verify** a finished", "5. **After merge**");
        for rule in [
            "<scratch>/pr<n>/review-<round>.md",
            "`pass <head sha>: <m> minor, <k> nit`",
            "`fail <head sha>: <b> blocking, <m> minor, <k> nit`",
            "review-<round>-<axis>.md",
            "`<scratch>/pr<n>/review-<round>-blocking.md`",
            "`gh pr comment <n> --body-file`",
            "can't read your scratch dir",
        ] {
            assert!(verify.contains(rule), "Verify misses {rule:?}");
        }
        let handoffs = section("# Handoffs\n", "\n## Your own handoff\n");
        assert!(
            handoffs.contains("current review file"),
            "Handoffs misses the review file"
        );
    }

    #[test]
    fn later_review_rounds_run_the_reviewer_on_sonnet() {
        let verify = section("4. **Verify** a finished", "5. **After merge**");
        assert!(
            verify.contains(
                "A first review uses the reviewer as defined; later rounds pass `model: sonnet`"
            ),
            "{verify}"
        );
    }

    #[test]
    fn a_wake_re_arms_with_its_first_action_and_reads_the_output_once() {
        let watch = section("2. **Watch.**", "3. **On wake,**");
        let heartbeat = section("- **Heartbeat.**", "- **After a restart**");
        for (name, text) in [("Watch", watch), ("Heartbeat", heartbeat)] {
            for rule in [
                "run `loopherd status` and re-arm in the same message as your first action",
                "unless the wake needs a handoff",
                "Read the watch's output once",
            ] {
                assert!(text.contains(rule), "{name} misses {rule:?}");
            }
        }
    }

    #[test]
    fn the_shepherds_handoff_lists_reports_waiting_on_it_even_unwatched_ones() {
        let own = section("\n## Your own handoff\n", "\n# ");
        for rule in [
            "`loopherd reports --all --since <whichever is earlier: your session start or your oldest report not acted on>`",
            "every `question` or `done` report you haven't acted on, gate requests included",
            "who is waiting on what",
            "whether or not a watch is armed",
            "from an attended member",
            "an earlier wake already printed",
            "`reports --all` marks nothing read",
        ] {
            assert!(
                own.contains(rule),
                "Your own handoff misses {rule:?}: {own}"
            );
        }
        for stale in ["may not print it for hours", "<your last watch wake"] {
            assert!(
                !own.contains(stale),
                "Your own handoff still says {stale:?}: {own}"
            );
        }
        let read = own.find("reports --all --since").unwrap();
        let write = own.find("Write your handoff with").unwrap();
        assert!(read < write, "reading reports comes after writing: {own}");
    }

    /// The step's repo's runbook, then the one the shepherd runs beside, then the handoff, and
    /// the runbook the chain picked wins (D216).
    pub(crate) fn assert_fallback_chain(text: &str) {
        let chain = [
            "the procedure in the runbook of the step's repo (the repo its work is in)",
            "else in the runbook of the repo you run in",
            "else the handoff's method",
            "where the runbook it falls to and the handoff disagree, that runbook wins",
        ];
        let at: Vec<usize> = chain
            .iter()
            .map(|link| {
                text.find(link)
                    .unwrap_or_else(|| panic!("misses {link:?}: {text}"))
            })
            .collect();
        assert!(at.is_sorted(), "fallback chain out of order: {text}");
    }

    #[test]
    fn a_resumed_shepherd_reads_the_runbook_before_the_handoffs_next_steps() {
        let own = section("\n## Your own handoff\n", "\n# ");
        let resume = &own[own.find("In a fresh session").expect(&own)..];
        let runbook = resume
            .find("read the shepherd runbook of the repo you run in and of each repo your herds sit in")
            .expect(resume);
        let next_steps = resume.find("carry on from its next steps").expect(resume);
        assert!(runbook < next_steps, "{resume}");
        assert!(resume.contains("that runbook wins"), "{resume}");
        assert!(
            resume.contains(
                "the herd file's `repo =`), where each has one (`docs/agents/shepherd.md`"
            ),
            "{resume}"
        );
        assert_fallback_chain(resume);
    }

    #[test]
    fn a_handoffs_next_step_names_the_work_and_the_runbooks_procedure_not_a_method() {
        let handoffs = section("# Handoffs\n", "**Restart**");
        for rule in [
            "A shepherd's next step names the work and, where the runbook of the step's repo (the repo its work is in), else the runbook of the repo the shepherd runs in, has a procedure for it, points to that instead of a skill or method of its own",
            "grill <task> per <repo>'s runbook, Grilling section",
            "where neither has one, the step names the method",
            "Where a handoff and that runbook disagree, the runbook wins",
            "A lead's procedures live in its prompt file",
            "never to a runbook",
        ] {
            assert!(
                handoffs.contains(rule),
                "Handoffs misses {rule:?}: {handoffs}"
            );
        }
    }

    #[test]
    fn a_leads_handoff_stops_every_background_shell_not_only_its_watch() {
        let handoffs = section("# Handoffs\n", "\n## Your own handoff\n");
        let own = section("- **Your own handoff.**", "- **Your checkout**");
        let step = section("6. **Handoff:**", "What differs from the shepherd:");
        let restarts = section("**A lead restarts itself.**", "\n\n");
        for (name, text) in [
            ("A lead restarts itself", restarts),
            ("Handoffs", handoffs),
            ("Your own handoff", own),
            ("Handoff step", step),
        ] {
            assert!(
                text.contains("every background shell and Monitor"),
                "{name} names only the watch: {text}"
            );
        }
    }

    #[test]
    fn a_prs_review_shells_stop_before_its_scratch_dir_is_removed() {
        let shepherd = section("5. **After merge** (confirm", "6. **Triage**");
        let lead = section("5. **After merge** (`gh pr view", "6. **Handoff:**");
        let handoffs = section("# Handoffs\n", "The handoff file has a fixed outline");
        for (name, text) in [
            ("Shepherd After merge", shepherd),
            ("Lead After merge", lead),
            ("Handoffs", handoffs),
        ] {
            assert!(
                text.contains(
                    "stop (TaskStop) every background shell or Monitor still running for \
                     that PR's review"
                ),
                "{name} removes the PR's directory without stopping its shells: {text}"
            );
        }
    }

    #[test]
    fn a_leads_wait_on_a_process_runs_in_the_call_that_started_it() {
        let skill = corpus().split_whitespace().collect::<Vec<_>>().join(" ");
        for rule in [
            "Each Bash call also has its own pid namespace: `pgrep` or `kill` sees only \
             processes that same call started, so polling from another call reads done at once, \
             and only TaskStop stops another call's shell.",
            "Run the long command itself as the background task and act on its completion \
             notification.",
            "A wait inside that one call uses `cmd & pid=$!; …; wait $pid`",
            "`pgrep -f <pattern>`, that matches the waiting shell's own command line",
            "`pgrep -f \"[t]arget-…\"`",
        ] {
            assert!(skill.contains(rule), "the skill misses {rule:?}");
        }
        for wrong in ["kill -0", "or kill it"] {
            assert!(!skill.contains(wrong), "the skill still says {wrong:?}");
        }
    }

    /// Each topic a `loopherd docs <topic>` names in `text`, placeholders left out.
    fn docs_links(text: &str) -> Vec<String> {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        text.split("`loopherd docs ")
            .skip(1)
            .map(|rest| rest.split(['`', ' ']).next().unwrap().to_owned())
            .filter(|topic| !topic.starts_with(['<', '[']))
            .collect()
    }

    #[test]
    fn every_loopherd_docs_link_names_a_shipped_topic() {
        let texts = crate::references::ALL
            .iter()
            .map(|r| (r.topic, r.text()))
            .chain([("skill", SKILL.to_owned())]);
        for (name, text) in texts {
            for topic in docs_links(&text) {
                assert!(
                    crate::references::find(&topic).is_some(),
                    "{name} links `loopherd docs {topic}`, which isn't in ALL"
                );
            }
        }
    }

    #[test]
    fn a_docs_link_to_an_unknown_topic_is_caught() {
        let links = docs_links(
            "read `loopherd docs nowhere`, then `loopherd\n docs <topic>` or `loopherd docs [<topic>]`",
        );
        assert_eq!(links, ["nowhere"]);
        assert!(crate::references::find("nowhere").is_none());
    }

    #[test]
    fn the_router_and_cores_link_each_detail_topic_by_its_docs_name() {
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let cores = ["shepherd", "lead"].map(|core| flat(super::section(core).unwrap()));
        for topic in DETAIL_TOPICS {
            assert!(
                crate::references::find(topic).is_some(),
                "{topic} isn't in ALL"
            );
            let link = format!("`loopherd docs {topic}`");
            assert!(flat(router()).contains(&link), "the router misses {link}");
            assert!(
                cores.iter().any(|core| core.contains(&link)),
                "no core links {link}"
            );
        }
    }

    #[test]
    fn the_references_section_names_every_shipped_reference() {
        let references = super::section("references")
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for reference in &crate::references::ALL {
            let file = format!("`references/{}`", reference.file_name());
            let docs = format!("`loopherd docs {}`", reference.topic);
            assert!(
                references.contains(&file) || references.contains(&docs),
                "neither {file} nor {docs} in {references}"
            );
        }
        assert!(
            references.contains("`loopherd docs <topic>`"),
            "{references}"
        );
    }

    #[test]
    fn setting_up_a_project_points_to_the_herd_file_and_runbook_references() {
        let (_, setup) = SKILL.split_once("\n### Setting up a project\n").unwrap();
        let (setup, _) = setup.split_once("\n### ").unwrap();
        for file in ["`references/herd-file.md`", "`references/runbook.md`"] {
            assert!(setup.contains(file), "no {file} in {setup}");
        }
        let setup = setup.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            setup.contains(
                "`references/herd-file.md` explains each key and the lead prompt's placeholders."
            ),
            "{setup}"
        );
    }

    #[test]
    fn the_setup_docs_first_shepherd_prompt_reads_the_router_then_the_core() {
        let setup = include_str!("../docs/setup.md");
        let (_, prompt) = setup.split_once("You're the shepherd for the").unwrap();
        let (prompt, _) = prompt.split_once("```").unwrap();
        let prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            prompt.contains(
                "Run `loopherd --skill`, then its Shepherd section, `loopherd --skill --section shepherd`"
            ),
            "{prompt}"
        );
    }

    #[test]
    fn names_nothing_from_this_repo() {
        // init writes these into any repo, so the skill may name them.
        let skill = [
            "docs/agents/issue-tracker.md",
            "docs/agents/loopherd.md",
            "docs/agents/shepherd.md",
        ]
        .iter()
        .fold(corpus(), |skill, path| skill.replace(path, ""));
        for word in [
            "lh-",
            "LH-",
            "Trello",
            "trello",
            "junderdo",
            "loopherd-cards",
            "loopherd-core",
            "docs/",
            "cargo",
        ] {
            assert!(!skill.contains(word), "the skill names {word:?}");
        }
    }

    /// What follows the first word of each `| \`<member> <kind> …\` |` row in the line table.
    fn table_kinds() -> Vec<String> {
        corpus()
            .lines()
            .filter_map(|l| l.trim().strip_prefix("| `"))
            .filter_map(|l| l.split_once('`').map(|(cell, _)| cell))
            .filter_map(|cell| cell.split_once(' ').map(|(_, kind)| kind.to_owned()))
            .collect()
    }

    #[test]
    fn the_line_table_covers_every_line_watch_prints() {
        let reports = Kind::value_variants()
            .iter()
            .map(|k| k.to_possible_value().unwrap().get_name().to_owned());
        let others = crate::watch::line::ALL.map(String::from);
        let table = table_kinds();
        for kind in reports.chain(others) {
            let row = |cell: &String| {
                cell.strip_prefix(kind.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
            };
            assert!(table.iter().any(row), "no {kind} row in {table:?}");
        }
    }

    #[test]
    fn install_writes_the_router_byte_equal_and_reruns_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write(dir.path()).unwrap());
        assert_eq!(fs::read(path(dir.path())).unwrap(), router().as_bytes());
        assert!(!write(dir.path()).unwrap());
        assert_eq!(fs::read(path(dir.path())).unwrap(), router().as_bytes());
    }

    #[test]
    fn install_overwrites_an_edited_skill() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("loopherd")).unwrap();
        fs::write(path(dir.path()), "old").unwrap();
        assert!(write(dir.path()).unwrap());
        assert_eq!(fs::read(path(dir.path())).unwrap(), router().as_bytes());
    }

    #[test]
    fn install_replaces_a_symlinked_skill_and_leaves_its_target_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles-skill.md");
        fs::write(&target, "mine").unwrap();
        fs::create_dir_all(dir.path().join("loopherd")).unwrap();
        std::os::unix::fs::symlink(&target, path(dir.path())).unwrap();

        assert!(write(dir.path()).unwrap());

        assert_eq!(fs::read_to_string(&target).unwrap(), "mine");
        assert_eq!(fs::read(path(dir.path())).unwrap(), router().as_bytes());
        assert!(!fs::symlink_metadata(path(dir.path())).unwrap().is_symlink());
    }

    #[test]
    fn remove_deletes_the_skill_and_its_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        assert!(remove(dir.path()).unwrap());
        assert!(!dir.path().join("loopherd").exists());
        assert!(!remove(dir.path()).unwrap());
    }

    #[test]
    fn remove_keeps_other_files_beside_the_skill() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        fs::write(dir.path().join("loopherd/notes.md"), "mine").unwrap();
        assert!(remove(dir.path()).unwrap());
        assert!(!path(dir.path()).exists());
        assert!(dir.path().join("loopherd/notes.md").exists());
    }

    fn references(dir: &Path) -> PathBuf {
        dir.join("loopherd/references")
    }

    #[test]
    fn install_writes_every_reference_and_reruns_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(write(dir.path()).unwrap());
        for reference in &crate::references::ALL {
            let written = fs::read_to_string(references(dir.path()).join(reference.file_name()));
            assert_eq!(written.unwrap(), reference.text(), "{}", reference.topic);
        }
        assert!(!write(dir.path()).unwrap());
        assert_eq!(
            stale_references(&dir.path().join("loopherd")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn install_updates_a_stale_reference_and_keeps_the_humans_files() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        let refs = references(dir.path());
        fs::write(refs.join("tour.md"), "old").unwrap();
        fs::write(refs.join("my-notes.md"), "mine").unwrap();
        fs::create_dir(refs.join("mine")).unwrap();
        fs::write(refs.join("mine/notes.md"), "mine").unwrap();
        assert_eq!(stale_references(&dir.path().join("loopherd")), ["tour.md"]);

        assert!(write(dir.path()).unwrap());

        let tour = crate::references::find("tour").unwrap().text();
        assert_eq!(fs::read_to_string(refs.join("tour.md")).unwrap(), tour);
        assert_eq!(
            fs::read_to_string(refs.join("my-notes.md")).unwrap(),
            "mine"
        );
        assert_eq!(
            fs::read_to_string(refs.join("mine/notes.md")).unwrap(),
            "mine"
        );
        assert_eq!(
            stale_references(&dir.path().join("loopherd")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn remove_keeps_the_humans_files_in_references() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        let refs = references(dir.path());
        fs::write(refs.join("my-notes.md"), "mine").unwrap();

        assert!(remove(dir.path()).unwrap());

        assert!(!path(dir.path()).exists());
        assert!(!refs.join("tour.md").exists());
        let left: Vec<_> = fs::read_dir(&refs)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["my-notes.md"]);
    }

    #[test]
    fn install_replaces_a_symlinked_references_dir_and_leaves_its_target_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("mine");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("notes.md"), "mine").unwrap();
        fs::create_dir_all(dir.path().join("loopherd")).unwrap();
        std::os::unix::fs::symlink(&target, references(dir.path())).unwrap();

        write(dir.path()).unwrap();

        assert!(
            fs::symlink_metadata(references(dir.path()))
                .unwrap()
                .is_dir()
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    }

    #[test]
    fn remove_deletes_the_references_too() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        assert!(remove(dir.path()).unwrap());
        assert!(!dir.path().join("loopherd").exists());
    }

    #[test]
    fn remove_deletes_references_left_without_a_skill() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        fs::remove_file(path(dir.path())).unwrap();
        assert!(remove(dir.path()).unwrap());
        assert!(!dir.path().join("loopherd").exists());
    }

    #[test]
    fn install_and_remove_delete_a_retired_reference_and_doctor_counts_it() {
        let retired = crate::references::RETIRED[0];
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        let refs = references(dir.path());
        fs::write(refs.join(retired), "shipped once").unwrap();

        assert_eq!(stale_references(&dir.path().join("loopherd")), [retired]);
        assert!(write(dir.path()).unwrap());
        assert!(!refs.join(retired).exists());

        fs::write(refs.join(retired), "shipped once").unwrap();
        assert!(remove(dir.path()).unwrap());
        assert!(!dir.path().join("loopherd").exists());
    }

    #[test]
    fn remove_fails_naming_a_directory_at_a_shipped_reference_name() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path()).unwrap();
        // Removed last, so a removal that deletes before checking fails this test.
        let last = crate::references::ALL.last().unwrap().file_name();
        let blocked = references(dir.path()).join(last);
        fs::remove_file(&blocked).unwrap();
        fs::create_dir(&blocked).unwrap();
        let before = stale_references(&dir.path().join(NAME));

        let err = format!("{:#}", remove(dir.path()).unwrap_err());

        assert!(err.contains(&blocked.display().to_string()), "{err}");
        assert!(blocked.is_dir());
        assert!(path(dir.path()).is_file());
        assert_eq!(stale_references(&dir.path().join(NAME)), before);
    }

    fn linked(dir: &Path) -> Layout {
        Layout::Linked {
            real: dir.join(".agents/skills"),
            link: dir.join(".claude/skills"),
        }
    }

    #[test]
    fn a_linked_uninstall_that_cant_remove_a_reference_leaves_the_install_whole() {
        let dir = tempfile::tempdir().unwrap();
        let layout = linked(dir.path());
        install(&layout).unwrap();
        let real = dir.path().join(".agents/skills");
        let setup = references(&real).join("setup.md");
        fs::remove_file(&setup).unwrap();
        fs::create_dir(&setup).unwrap();
        let before = stale_references(&real.join(NAME));

        let err = format!("{:#}", uninstall(&layout).unwrap_err());

        assert!(err.contains(&setup.display().to_string()), "{err}");
        assert_eq!(
            link_state(&real, &dir.path().join(".claude/skills")),
            Link::Ours
        );
        assert!(path(&real).is_file());
        assert_eq!(stale_references(&real.join(NAME)), before);
    }

    #[test]
    fn a_linked_uninstall_over_an_old_copy_that_cant_remove_a_reference_leaves_both_whole() {
        let dir = tempfile::tempdir().unwrap();
        let layout = linked(dir.path());
        install(&layout).unwrap();
        let (real, link) = (
            dir.path().join(".agents/skills"),
            dir.path().join(".claude/skills"),
        );
        fs::remove_file(link.join(NAME)).unwrap();
        old_copy(dir.path());
        let setup = references(&real).join("setup.md");
        fs::remove_file(&setup).unwrap();
        fs::create_dir(&setup).unwrap();
        let before = stale_references(&real.join(NAME));

        let err = format!("{:#}", uninstall(&layout).unwrap_err());

        assert!(err.contains(&setup.display().to_string()), "{err}");
        assert_eq!(link_state(&real, &link), Link::OldCopy);
        assert!(path(&real).is_file());
        assert_eq!(stale_references(&real.join(NAME)), before);
    }

    #[test]
    fn a_skill_md_that_isnt_loopherds_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join(".claude/skills/loopherd");
        fs::create_dir_all(&at).unwrap();
        fs::write(at.join("SKILL.md"), "---\nname: other\n---\n").unwrap();

        let outcome = install(&linked(dir.path())).unwrap();

        assert!(outcome.left_alone.is_some(), "{outcome:?}");
        assert_eq!(
            fs::read_to_string(at.join("SKILL.md")).unwrap(),
            "---\nname: other\n---\n"
        );
    }

    #[test]
    fn a_file_where_the_link_goes_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".claude/skills")).unwrap();
        fs::write(dir.path().join(".claude/skills/loopherd"), "mine").unwrap();

        let outcome = install(&linked(dir.path())).unwrap();

        assert_eq!(
            outcome.left_alone.as_deref(),
            Some("isn't a directory or symlink")
        );
    }

    #[test]
    fn an_absolute_link_to_the_skill_counts_as_ours() {
        let dir = tempfile::tempdir().unwrap();
        let layout = linked(dir.path());
        install(&layout).unwrap();
        let at = dir.path().join(".claude/skills/loopherd");
        fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink(dir.path().join(".agents/skills/loopherd"), &at).unwrap();

        assert_eq!(
            link_state(
                &dir.path().join(".agents/skills"),
                &dir.path().join(".claude/skills")
            ),
            Link::Ours
        );
        assert!(uninstall(&layout).unwrap().link);
        assert!(fs::symlink_metadata(&at).is_err());
    }
    fn old_copy(dir: &Path) {
        let at = dir.join(".claude/skills/loopherd");
        fs::create_dir_all(&at).unwrap();
        fs::write(at.join("SKILL.md"), "---\nname: loopherd\n---\nold\n").unwrap();
    }

    fn installs_at_once(layout: &Layout) -> Vec<Outcome> {
        std::thread::scope(|s| {
            let runs: Vec<_> = (0..8).map(|_| s.spawn(|| install(layout))).collect();
            runs.into_iter()
                .map(|r| r.join().unwrap().unwrap())
                .collect()
        })
    }

    #[test]
    fn concurrent_installs_all_succeed_and_leave_one_link() {
        for migrate in [false, true] {
            for _ in 0..20 {
                let dir = tempfile::tempdir().unwrap();
                if migrate {
                    old_copy(dir.path());
                }
                let layout = linked(dir.path());

                let outcomes = installs_at_once(&layout);

                assert!(outcomes.iter().any(|o| o.link), "{outcomes:?}");
                assert!(outcomes.iter().all(|o| o.left_alone.is_none()));
                let (real, link) = (
                    dir.path().join(".agents/skills"),
                    dir.path().join(".claude/skills"),
                );
                assert_eq!(link_state(&real, &link), Link::Ours);
                let names: Vec<_> = fs::read_dir(&link)
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                assert_eq!(names, ["loopherd"]);
                let mut names: Vec<_> = fs::read_dir(real.join("loopherd"))
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                names.sort();
                assert_eq!(names, ["SKILL.md", "references"]);
                let references = fs::read_dir(real.join("loopherd/references")).unwrap();
                assert_eq!(references.count(), crate::references::ALL.len());
            }
        }
    }

    #[test]
    fn install_sweeps_leftover_swap_entries_and_leaves_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".claude/skills");
        let stranded = link.join(".loopherd.123-0.old");
        fs::create_dir_all(&stranded).unwrap();
        fs::write(stranded.join("SKILL.md"), "---\nname: loopherd\n---\nold\n").unwrap();
        fs::create_dir_all(link.join(".loopherd.123-1.old")).unwrap();
        let exchanged = link.join(".loopherd.9-0.tmp");
        fs::create_dir_all(&exchanged).unwrap();
        fs::write(
            exchanged.join("SKILL.md"),
            "---\nname: loopherd\n---\nold\n",
        )
        .unwrap();
        let mine_tmp = link.join(".loopherd.mine.tmp");
        fs::create_dir_all(&mine_tmp).unwrap();
        fs::write(mine_tmp.join("notes.md"), "mine").unwrap();
        std::os::unix::fs::symlink(
            "../../.agents/skills/loopherd",
            link.join(".loopherd.123-0.tmp"),
        )
        .unwrap();
        let mine = link.join(".loopherd.mine.old");
        fs::create_dir_all(&mine).unwrap();
        fs::write(mine.join("notes.md"), "mine").unwrap();

        install(&linked(dir.path())).unwrap();

        let mut names: Vec<_> = fs::read_dir(&link)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [".loopherd.mine.old", ".loopherd.mine.tmp", "loopherd"]
        );
        assert_eq!(fs::read_to_string(mine.join("notes.md")).unwrap(), "mine");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exchange_swaps_a_directory_and_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir(&a).unwrap();
        std::os::unix::fs::symlink("target", &b).unwrap();

        exchange(&a, &b).unwrap();

        assert_eq!(fs::read_link(&a).unwrap(), Path::new("target"));
        assert!(fs::symlink_metadata(&b).unwrap().is_dir());
    }

    #[test]
    fn a_failed_exchange_falls_back_to_the_two_renames() {
        for errno in [libc::EINVAL, libc::ENOSYS, libc::EPERM, libc::EOPNOTSUPP] {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path().join("loopherd");
            fs::create_dir(&at).unwrap();
            fs::write(at.join("SKILL.md"), "---\nname: loopherd\n---\nold\n").unwrap();
            let refuse = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(errno));

            replace_old_copy(
                Path::new("target"),
                &at,
                refuse,
                |from: &Path, to: &Path| fs::rename(from, to),
            )
            .unwrap();

            assert_eq!(fs::read_link(&at).unwrap(), Path::new("target"), "{errno}");
            let names: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names, ["loopherd"], "{errno}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_exchange_that_took_effect_but_errored_keeps_the_real_skill() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("SKILL.md"), "real").unwrap();
        let at = dir.path().join("loopherd");
        fs::create_dir(&at).unwrap();
        fs::write(at.join("SKILL.md"), "---\nname: loopherd\n---\nold\n").unwrap();
        let swap_then_fail = |a: &Path, b: &Path| {
            exchange(a, b).unwrap();
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        };

        replace_old_copy(
            Path::new("real"),
            &at,
            swap_then_fail,
            |from: &Path, to: &Path| fs::rename(from, to),
        )
        .unwrap();

        assert_eq!(fs::read_to_string(real.join("SKILL.md")).unwrap(), "real");
        assert_eq!(fs::read_link(&at).unwrap(), Path::new("real"));
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["loopherd", "real"]);
    }

    #[test]
    fn a_failed_exchange_and_link_rename_keeps_the_old_copy_and_drops_the_temp_link() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("loopherd");
        fs::create_dir(&at).unwrap();
        fs::write(at.join("SKILL.md"), "---\nname: loopherd\n---\nold\n").unwrap();
        let refuse = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        let rename = |from: &Path, to: &Path| match from.extension() == Some("tmp".as_ref()) {
            true => Err(std::io::Error::other("refused")),
            false => fs::rename(from, to),
        };

        let err = replace_old_copy(Path::new("target"), &at, refuse, rename).unwrap_err();

        let err = format!("{err:#}");
        assert!(err.contains(&format!("link {}", at.display())), "{err}");
        assert_eq!(
            fs::read_to_string(at.join("SKILL.md")).unwrap(),
            "---\nname: loopherd\n---\nold\n"
        );
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["loopherd"]);
    }

    #[test]
    fn install_leaves_symlinks_at_names_loopherd_did_not_pick() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".claude/skills");
        fs::create_dir_all(&link).unwrap();
        let mine = [
            ".loopherd.backup.tmp",
            ".loopherd.1-x.old",
            ".loopherd.-1.old",
            ".loopherd.1-.tmp",
            ".loopherd.1-2-3.old",
            ".loopherd.+1-2.old",
            ".loopherd.1-+2.old",
            ".loopherd.\u{661}-2.old",
            ".loopherd.1-\u{662}.old",
            ".loopherd.1.2-3.old",
            ".loopherd.x1-2.old",
        ];
        for name in mine {
            std::os::unix::fs::symlink(dir.path(), link.join(name)).unwrap();
        }
        // What the sweep deletes under a swap name, so only the names save these.
        let copy = link.join(".loopherd.backup.old");
        fs::create_dir(&copy).unwrap();
        let text = "---\nname: loopherd\n---\nmine\n";
        fs::write(copy.join("SKILL.md"), text).unwrap();
        fs::create_dir(link.join(".loopherd.empty.old")).unwrap();

        install(&linked(dir.path())).unwrap();

        let mut names: Vec<_> = fs::read_dir(&link)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut expected: Vec<_> = mine
            .iter()
            .chain(&[".loopherd.backup.old", ".loopherd.empty.old", "loopherd"])
            .copied()
            .collect();
        expected.sort();
        assert_eq!(names, expected);
        assert_eq!(fs::read_to_string(copy.join("SKILL.md")).unwrap(), text);
    }

    #[test]
    fn install_sweeps_a_leftover_old_symlink_without_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".claude/skills");
        let mine = dir.path().join("mine");
        fs::create_dir_all(&mine).unwrap();
        fs::write(mine.join("SKILL.md"), "---\nname: loopherd\n---\nmine\n").unwrap();
        fs::create_dir_all(&link).unwrap();
        std::os::unix::fs::symlink(&mine, link.join(".loopherd.123-1.old")).unwrap();

        install(&linked(dir.path())).unwrap();

        let names: Vec<_> = fs::read_dir(&link)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["loopherd"]);
        assert_eq!(
            fs::read_to_string(mine.join("SKILL.md")).unwrap(),
            "---\nname: loopherd\n---\nmine\n"
        );
    }

    #[test]
    fn removing_an_old_copy_never_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("SKILL.md"), "real").unwrap();
        let aside = dir.path().join(".loopherd.1-1.old");
        std::os::unix::fs::symlink("real", &aside).unwrap();

        remove_old_copy(&aside);

        assert_eq!(fs::read_to_string(real.join("SKILL.md")).unwrap(), "real");
    }

    #[test]
    fn a_failed_put_back_names_where_the_old_copy_was_left() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, at, aside) = (
            dir.path().join(".loopherd.1-0.tmp"),
            dir.path().join("loopherd"),
            dir.path().join(".loopherd.1-1.old"),
        );
        fs::create_dir(&at).unwrap();
        std::os::unix::fs::symlink("target", &tmp).unwrap();
        let rename = |from: &Path, to: &Path| match from == at {
            true => fs::rename(from, to),
            false => Err(std::io::Error::other("refused")),
        };

        let err = format!(
            "{:#}",
            swap_by_renames(&tmp, &at, &aside, rename).unwrap_err()
        );

        assert!(err.contains(&aside.display().to_string()), "{err}");
        assert!(fs::symlink_metadata(&aside).unwrap().is_dir());
    }

    #[test]
    fn a_failed_link_with_the_old_copy_put_back_says_only_the_link_failed() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, at, aside) = (
            dir.path().join(".loopherd.1-0.tmp"),
            dir.path().join("loopherd"),
            dir.path().join(".loopherd.1-1.old"),
        );
        fs::create_dir(&at).unwrap();
        std::os::unix::fs::symlink("target", &tmp).unwrap();
        let rename = |from: &Path, to: &Path| match from == tmp {
            true => Err(std::io::Error::other("refused")),
            false => fs::rename(from, to),
        };

        let err = format!(
            "{:#}",
            swap_by_renames(&tmp, &at, &aside, rename).unwrap_err()
        );

        assert!(!err.contains(&aside.display().to_string()), "{err}");
        assert!(fs::symlink_metadata(&at).unwrap().is_dir());
    }

    #[test]
    fn a_link_made_by_another_writer_after_the_check_counts_as_made() {
        let dir = tempfile::tempdir().unwrap();
        install(&linked(dir.path())).unwrap();
        let (real, link) = (
            dir.path().join(".agents/skills"),
            dir.path().join(".claude/skills"),
        );

        let made = place_link(&real, &link, Link::Missing).unwrap();

        assert!(!made);
        assert_eq!(link_state(&real, &link), Link::Ours);
    }

    #[test]
    fn a_link_that_cant_be_made_over_a_foreign_entry_fails() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".claude/skills");
        fs::create_dir_all(&link).unwrap();
        fs::write(link.join("loopherd"), "mine").unwrap();
        let real = dir.path().join(".agents/skills");
        write(&real).unwrap();

        let err = place_link(&real, &link, Link::Missing).unwrap_err();

        assert!(format!("{err:#}").contains("File exists"), "{err:#}");
        assert_eq!(fs::read_to_string(link.join("loopherd")).unwrap(), "mine");
    }

    #[test]
    fn install_and_remove_refuse_a_symlinked_skill_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("dotfiles/loopherd");
        fs::create_dir_all(&mine).unwrap();
        fs::write(mine.join("SKILL.md"), "mine").unwrap();
        fs::create_dir_all(dir.path().join(".agents/skills")).unwrap();
        std::os::unix::fs::symlink(&mine, dir.path().join(".agents/skills/loopherd")).unwrap();
        let layout = linked(dir.path());

        let installed = install(&layout).unwrap_err().to_string();
        let removed = uninstall(&layout).unwrap_err().to_string();

        for err in [installed, removed] {
            assert!(err.contains("is a symlink"), "{err}");
        }
        assert_eq!(fs::read_to_string(mine.join("SKILL.md")).unwrap(), "mine");
        assert!(fs::symlink_metadata(dir.path().join(".claude/skills/loopherd")).is_err());
    }

    #[test]
    fn our_link_dangling_after_the_skill_is_deleted_is_still_ours_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = linked(dir.path());
        install(&layout).unwrap();
        fs::remove_dir_all(dir.path().join(".agents/skills/loopherd")).unwrap();
        let (real, link) = (
            dir.path().join(".agents/skills"),
            dir.path().join(".claude/skills"),
        );

        assert_eq!(link_state(&real, &link), Link::Ours);
        assert!(uninstall(&layout).unwrap().link);
        assert!(fs::symlink_metadata(link.join("loopherd")).is_err());
    }

    #[test]
    fn another_dangling_link_is_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".claude/skills");
        fs::create_dir_all(&link).unwrap();
        std::os::unix::fs::symlink("../../gone/loopherd", link.join("loopherd")).unwrap();

        let state = link_state(&dir.path().join(".agents/skills"), &link);

        assert_eq!(state, Link::Foreign("points to ../../gone/loopherd".into()));
    }

    fn resolve(
        settings: Option<&Path>,
        home: Option<&Path>,
        claude: Option<&Path>,
    ) -> Option<Layout> {
        Layout::resolve(None, settings, home.map(Into::into), claude.map(Into::into)).unwrap()
    }

    #[test]
    fn settings_in_the_claude_dir_take_the_home_layout() {
        let dir = tempfile::tempdir().unwrap();
        let (home, claude) = (dir.path().join("home"), dir.path().join("home/.claude"));
        fs::create_dir_all(&claude).unwrap();

        let layout = resolve(
            Some(&claude.join("settings.json")),
            Some(&home),
            Some(&claude),
        );

        assert_eq!(
            layout,
            Some(Layout::Linked {
                real: home.join(".agents/skills"),
                link: claude.join("skills")
            })
        );
    }

    #[test]
    fn settings_elsewhere_keep_both_dirs_beside_them_without_home() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");

        let layout = resolve(Some(&settings), None, Some(&dir.path().join("claude")));

        assert_eq!(
            layout,
            Some(Layout::Linked {
                real: dir.path().join(".agents/skills"),
                link: dir.path().join("skills")
            })
        );
    }

    #[test]
    fn without_home_the_home_layout_is_none() {
        let claude = Path::new("/cfg/claude");
        assert_eq!(resolve(None, None, Some(claude)), None);
        assert_eq!(
            resolve(Some(&claude.join("settings.json")), None, Some(claude)),
            None
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    fn linked(dir: &Path) -> Layout {
        Layout::Linked {
            real: dir.join(".agents/skills"),
            link: dir.join(".claude/skills"),
        }
    }

    fn is_junction(at: &Path) -> bool {
        junction::exists(at).unwrap()
    }

    #[test]
    fn the_skill_installs_as_a_junction_that_reads_through() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join(".claude/skills/loopherd");

        let outcome = install(&linked(dir.path())).unwrap();

        assert!(outcome.link);
        assert!(is_junction(&at));
        assert_eq!(fs::read_to_string(at.join("SKILL.md")).unwrap(), router());
        assert_eq!(
            link_state(
                &dir.path().join(".agents/skills"),
                &dir.path().join(".claude/skills")
            ),
            Link::Ours
        );
    }

    #[test]
    fn the_junction_reaches_the_skill_when_the_claude_dir_is_itself_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles/claude");
        fs::create_dir_all(&dotfiles).unwrap();
        junction::create(&dotfiles, dir.path().join(".claude")).unwrap();

        install(&linked(dir.path())).unwrap();

        let at = dir.path().join(".claude/skills/loopherd");
        assert_eq!(fs::read_to_string(at.join("SKILL.md")).unwrap(), router());
        assert_eq!(
            link_state(
                &dir.path().join(".agents/skills"),
                &dir.path().join(".claude/skills")
            ),
            Link::Ours
        );
    }

    #[test]
    fn installing_again_keeps_the_junction() {
        let dir = tempfile::tempdir().unwrap();
        install(&linked(dir.path())).unwrap();

        let again = install(&linked(dir.path())).unwrap();

        assert!(!again.link);
        assert!(is_junction(&dir.path().join(".claude/skills/loopherd")));
    }

    #[test]
    fn an_old_copy_is_replaced_by_the_junction() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join(".claude/skills/loopherd");
        fs::create_dir_all(&at).unwrap();
        fs::write(at.join("SKILL.md"), "---\nname: loopherd\n---\nold\n").unwrap();

        install(&linked(dir.path())).unwrap();

        assert!(is_junction(&at));
        assert_eq!(fs::read_to_string(at.join("SKILL.md")).unwrap(), router());
        let leftovers: Vec<_> = fs::read_dir(dir.path().join(".claude/skills"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["loopherd"]);
    }

    #[test]
    fn our_junction_dangling_after_the_skill_is_deleted_is_still_ours_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = linked(dir.path());
        install(&layout).unwrap();
        fs::remove_dir_all(dir.path().join(".agents/skills/loopherd")).unwrap();
        let (real, link) = (
            dir.path().join(".agents/skills"),
            dir.path().join(".claude/skills"),
        );

        assert_eq!(link_state(&real, &link), Link::Ours);
        assert!(uninstall(&layout).unwrap().link);
        assert!(fs::symlink_metadata(link.join("loopherd")).is_err());
    }

    #[test]
    fn uninstalling_removes_the_junction_and_the_skill() {
        let dir = tempfile::tempdir().unwrap();
        install(&linked(dir.path())).unwrap();

        uninstall(&linked(dir.path())).unwrap();

        assert!(fs::symlink_metadata(dir.path().join(".claude/skills/loopherd")).is_err());
        assert!(!dir.path().join(".agents/skills/loopherd/SKILL.md").exists());
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn an_install_waits_while_another_holds_the_skill_lock() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::Linked {
            real: dir.path().join(".agents/skills"),
            link: dir.path().join(".claude/skills"),
        };
        let link = dir.path().join(".claude/skills");
        fs::create_dir_all(&link).unwrap();
        let held = crate::lock::Lock::try_take(skill_lock(&link).1.unwrap())
            .unwrap()
            .expect("nothing else holds the lock");

        std::thread::scope(|s| {
            let run = s.spawn(|| install(&layout));
            std::thread::sleep(Duration::from_millis(500));
            assert!(!run.is_finished(), "install ran past a held lock");
            assert!(!dir.path().join(".agents/skills/loopherd").exists());

            drop(held);
            assert!(run.join().unwrap().unwrap().link);
        });
        assert_eq!(
            fs::read_to_string(dir.path().join(".claude/skills/loopherd/SKILL.md")).unwrap(),
            router()
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_install_waits_while_an_older_release_holds_the_link_dir() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::Linked {
            real: dir.path().join(".agents/skills"),
            link: dir.path().join(".claude/skills"),
        };
        let link = dir.path().join(".claude/skills");
        fs::create_dir_all(&link).unwrap();
        let held = crate::lock::Lock::try_take(fs::File::open(&link).unwrap())
            .unwrap()
            .expect("nothing else holds the lock");

        std::thread::scope(|s| {
            let run = s.spawn(|| install(&layout));
            std::thread::sleep(Duration::from_millis(500));
            assert!(!run.is_finished(), "install ran past a held link dir");

            drop(held);
            assert!(run.join().unwrap().unwrap().link);
        });
        assert!(!dir.path().join(".claude/.loopherd-skill.lock").exists());
    }

    #[test]
    fn the_shepherd_core_says_what_a_phone_message_may_start_and_what_waits_for_the_terminal() {
        let core = super::section("shepherd").unwrap();
        let core = core.split_whitespace().collect::<Vec<_>>().join(" ");
        for rule in [
            "`phone message <herd>/<seq> from <person>, sent <time>[, about <herd>]: <text>`",
            "It may start a herd's normal work",
            "trust: pairing, revoking, people, roles",
            "guards: `merge_guard`, sandbox and permission settings, `[lead]` switches",
            "credentials and secrets",
            "discarding work: `--force`, `--drop-branch`, deleting unmerged commits",
            "what a permission check refuses: never work around one",
            "Sent over an hour ago: answer a question, but check with the human before acting on \
             an instruction.",
            "Reply to each, briefly, with the command its line ends with",
            "no secrets, no pasted pane contents",
            "List any still unanswered in your handoff.",
        ] {
            assert!(core.contains(rule), "the shepherd core misses {rule:?}");
        }
    }
}
