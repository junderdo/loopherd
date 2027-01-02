//! Git worktrees for spawned agents.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::shell::run_within;

/// `path` without Windows' `\\?\` verbatim prefix, since Git for Windows
/// can't read its config under a verbatim `GIT_COMMON_DIR`. A path past 260
/// characters (255 for a share), or naming a reserved or untypable file,
/// stays verbatim.
pub(crate) fn plain_path(path: &Path) -> PathBuf {
    let simple = dunce::simplified(path);
    let Some(share) = simple.to_str().and_then(|s| s.strip_prefix(r"\\?\UNC\")) else {
        return simple.to_path_buf();
    };
    // dunce only strips drive paths, so it checks a share's names as a drive's.
    let as_drive = PathBuf::from(format!(r"\\?\C:\{share}"));
    if dunce::simplified(&as_drive) == as_drive {
        return simple.to_path_buf();
    }
    PathBuf::from(format!(r"\\{share}"))
}

/// [`std::fs::canonicalize`], spelled by [`plain_path`].
pub(crate) fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    Ok(plain_path(&std::fs::canonicalize(path)?))
}

/// Where the worktree for `branch` lives: `<parent>/worktrees/<slug>` when the
/// repo sits at `<project>/<project>/`, otherwise `<repo>-worktrees/<slug>`.
pub fn worktree_path(repo: &Path, branch: &str) -> PathBuf {
    let slug = branch.replace('/', "-");
    let name = repo.file_name().unwrap_or_default();
    let parent = repo.parent().unwrap_or(Path::new("/"));
    if parent.file_name() == Some(name) {
        parent.join("worktrees").join(slug)
    } else {
        let mut dir = name.to_os_string();
        dir.push("-worktrees");
        parent.join(dir).join(slug)
    }
}

/// Where `ensure_worktree` would put `branch`, without touching git state.
pub fn planned_worktree(repo: &Path, branch: &str) -> Result<PathBuf> {
    refuse_marked_clone(repo)?;
    Ok(find_worktree(repo, branch)?.unwrap_or_else(|| worktree_path(repo, branch)))
}

/// The main checkout of the repo containing `dir`, even from a linked worktree.
pub fn repo_root(dir: &Path) -> Result<PathBuf> {
    let common = git_common_dir(dir)
        .with_context(|| format!("{} is not in a git repo; pass --repo", dir.display()))?;
    checkout_above(&common)
}

/// [`repo_root`] failing with git's own reason and no hint.
pub fn checkout_root(dir: &Path) -> Result<PathBuf> {
    checkout_above(&git_common_dir(dir)?)
}

fn git_common_dir(dir: &Path) -> Result<PathBuf> {
    // For git's own reason when it won't read the repo (safe.directory, say); the
    // answer comes from the walk below, which no planted commondir can redirect.
    let asked = git_process()
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--git-dir"])
        .output()
        .context("run git")?;
    if !asked.status.success() {
        bail!(
            "git rev-parse --git-dir: {}",
            crate::private_names::output(&asked.stderr)
        );
    }
    let dir = canonical(dir).with_context(|| format!("{} is not a directory", dir.display()))?;
    let checkout = dir
        .ancestors()
        .find(|d| d.join(".git").exists())
        .with_context(|| format!("no .git in {} or above it", dir.display()))?;
    common_dir(checkout)
}

fn checkout_above(common: &Path) -> Result<PathBuf> {
    let root = common
        .parent()
        .with_context(|| format!("no checkout above {}", common.display()))?;
    canonical(root).with_context(|| format!("repo: {}", root.display()))
}

/// Returns a tree checked out on `branch`, reusing an existing one: a clone
/// of origin at [`worktree_path`], or a linked worktree made before members
/// got clones.
///
/// A local branch of the main checkout, else a branch on origin, is checked
/// out; otherwise the branch is created from origin's default branch. A kept
/// branch that origin's is ahead of is fast-forwarded to it, so the new member
/// sees what was pushed meanwhile.
///
/// `occupant` finds a live agent that may work in the worktree at the spawn
/// path, which is then never moved. It is asked before catch-up reaches origin
/// and again just before the fast-forward.
pub fn ensure_worktree(repo: &Path, branch: &str, occupant: Option<Occupant>) -> Result<PathBuf> {
    refuse_marked_clone(repo)?;
    if let Some(existing) = find_worktree(repo, branch)? {
        if same_dir(&existing, &worktree_path(repo, branch)) {
            catch_up_with_origin(repo, &existing, branch, occupant);
        }
        return Ok(existing);
    }
    fetch(repo)?;
    let path = worktree_path(repo, branch);
    let local = format!("refs/heads/{branch}");
    let remote = format!("origin/{branch}");
    let main = repo.to_str().context("repo path is not UTF-8")?;
    let refspec = format!("{local}:{local}");
    let fetch_local = ["fetch", "--quiet", main, &refspec];
    let base;
    let upstream = format!("--set-upstream-to={remote}");
    let checkout: Vec<Vec<&str>> = if has_ref(repo, &local) {
        let mut steps = vec![fetch_local.to_vec(), vec!["checkout", "--quiet", branch]];
        if has_ref(repo, &format!("refs/remotes/{remote}")) {
            steps.push(vec!["branch", "--quiet", &upstream]);
        }
        steps
    } else if has_ref(repo, &format!("refs/remotes/{remote}")) {
        vec![vec![
            "checkout", "--quiet", "--track", "-b", branch, &remote,
        ]]
    } else {
        base = default_branch(repo)?;
        vec![vec![
            "checkout",
            "--quiet",
            "--no-track",
            "-b",
            branch,
            &base,
        ]]
    };
    make_clone(repo, &path, &checkout)?;
    if has_ref(repo, &local) {
        catch_up_with_origin(repo, &path, branch, None);
    }
    Ok(path)
}

/// Names the main checkout a clone was made for, in the clone's config.
const CLONE_MARKER: &str = "loopherd.checkout";

/// Fails when `repo` is, or is a linked worktree of, a clone [`make_clone`]
/// made: its member writes the config that git run there would obey. A member
/// can unset the marker, so a caller with a ledger also asks
/// [`is_in_member_clone`].
pub(crate) fn refuse_marked_clone(repo: &Path) -> Result<()> {
    let config = common_dir(repo)?.join("config");
    let marked = config_values(&config, &["--get", CLONE_MARKER])?;
    if !marked.trim().is_empty() {
        bail!(not_a_main_checkout(repo));
    }
    Ok(())
}

pub(crate) fn not_a_main_checkout(repo: &Path) -> String {
    format!(
        "{} is a member's clone, not a main checkout",
        repo.display()
    )
}

/// Whether `repo`, or the git dir it uses, is inside `worktree`, which a
/// member of `main` was recorded in, without sharing `main`'s git dir as a
/// linked worktree does. Reads only paths, no config the member can write. A
/// `repo` with no `.git` is judged by its own path.
pub(crate) fn is_in_member_clone(repo: &Path, worktree: &Path, main: &Path) -> Result<bool> {
    let Ok(worktree) = worktree.canonicalize() else {
        return Ok(false);
    };
    let main_itself = main.canonicalize().is_ok_and(|main| main == worktree);
    let common = has_dot_git(repo).then(|| common_dir(repo)).transpose()?;
    let inside = std::iter::once(repo)
        .chain(common.as_deref())
        .any(|path| path.canonicalize().is_ok_and(|p| p.starts_with(&worktree)));
    let shares_mains =
        common.is_some_and(|common| common_dir(main).is_ok_and(|mains| same_dir(&mains, &common)));
    Ok(inside && !main_itself && !shares_mains)
}

/// Whether `dir` holds a `.git` of any kind; one that can't be looked at counts.
pub(crate) fn has_dot_git(dir: &Path) -> bool {
    !matches!(
        dir.join(".git").symlink_metadata(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Clones `repo`'s origin to `path`, borrowing `repo`'s objects only while it
/// copies, then runs each git call of `checkout` in it. Removes the clone if
/// one fails.
fn make_clone(repo: &Path, path: &Path, checkout: &[Vec<&str>]) -> Result<()> {
    refuse_marked_clone(repo)?;
    if let Some(why) = other_origin(repo, path)? {
        bail!("{} is {why}", path.display());
    }
    let url = origin_url(repo)?;
    let marker = format!("{CLONE_MARKER}={}", canonical(repo)?.display());
    let absolute = std::path::absolute(path).with_context(|| format!("{}", path.display()))?;
    let path_str = absolute.to_str().context("worktree path is not UTF-8")?;
    // git refuses a linked worktree as a reference; its common dir works.
    let reference = std::path::absolute(common_dir(repo)?)?;
    let reference = reference.to_str().context("repo path is not UTF-8")?;
    let carried: Vec<String> = carried_to_clones(repo)
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let mut args = vec![
        "clone",
        "--quiet",
        "--no-checkout",
        "--reference",
        reference,
        "--dissociate",
        "-c",
        &marker,
    ];
    let own = windows_settings(Path::new(reference));
    for setting in carried.iter().chain(&own) {
        args.extend(["-c", setting]);
    }
    args.extend([url.as_str(), path_str]);
    let mut command = plain_git(&crate::dirs::lasting(crate::dirs::env));
    command.args(&args);
    run_remote(repo, command, &args, remote_timeout()?)?;
    let checked_out = first_checkout_hooks(path).and_then(|hooks| {
        checkout
            .iter()
            .try_for_each(|args| clone_git(path, &hooks, args).map(drop))
    });
    if checked_out.is_err() {
        let left = remove_clone(path).ok().flatten();
        return naming_left(checked_out, left.as_slice());
    }
    Ok(())
}

/// The `core.hooksPath` setting for the first checkout in `clone`, whose work
/// tree is still empty. Hooks stay on there, for git-lfs to install its
/// `pre-push` (D248), but not from a folder the checkout writes, holding what a
/// member pushed: a relative one, or an absolute one inside `clone`, gives way
/// to the clone's `.git/hooks`. Any other absolute one stays, missing or not,
/// since the member's git looks there for what git-lfs installs.
fn first_checkout_hooks(clone: &Path) -> Result<String> {
    let mut command = plain_git(clone);
    let args = ["config", "--type=path", "--get", "core.hooksPath"];
    command.args(args);
    // Fails when it isn't set.
    let set = output(command, &args).unwrap_or_default();
    let users = Path::new(set.trim_end_matches(['\r', '\n']));
    let work_tree = canonical(clone).with_context(|| clone.display().to_string())?;
    let outside = users.has_root() && made_at(users).is_some_and(|at| !at.starts_with(&work_tree));
    let hooks = match outside {
        true => users.to_path_buf(),
        false => std::path::absolute(clone.join(".git/hooks"))?,
    };
    let hooks = hooks.to_str().context("hooks path is not UTF-8")?;
    Ok(format!("core.hooksPath={hooks}"))
}

/// Where absolute `path` is, or would be once made, through every symlink, one
/// to a missing target included. `None` when its links loop.
fn made_at(path: &Path) -> Option<PathBuf> {
    const MAX_LINKS: usize = 40;
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let (real, missing) = path.ancestors().find_map(|existing| {
            let real = canonical(existing).ok()?;
            Some((real, path.strip_prefix(existing).ok()?))
        })?;
        let mut names = missing.components();
        let Some(first) = names.next() else {
            return Some(real);
        };
        let next = match std::fs::read_link(real.join(first)) {
            Ok(target) => real.join(target).join(names.as_path()),
            Err(_) => crate::file_hook::lexical(&real.join(missing)),
        };
        if next == path {
            return Some(next);
        }
        path = next;
    }
    None
}

/// The main checkout's settings a clone gets, so it reaches origin, and
/// commits, as the main checkout does.
const CARRIED_TO_CLONES: &str =
    r"^(url\..*insteadof|protocol\..*allow|core\.sshcommand|user\..*|credential\..*)$";

/// Each of [`CARRIED_TO_CLONES`] in `repo`'s own config, with its value, in order.
fn carried_to_clones(repo: &Path) -> Vec<(String, String)> {
    git(
        repo,
        &["config", "--local", "--get-regexp", CARRIED_TO_CLONES],
    )
    .unwrap_or_default()
    .lines()
    .filter_map(|line| line.split_once(' '))
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect()
}

/// A clone on Windows reads paths past `MAX_PATH`, and keeps any LFS objects
/// in the main checkout's store, `common`'s `lfs`, so members share one
/// download. Nothing may prune that store from a clone, which knows only its
/// own refs.
#[cfg(windows)]
fn windows_settings(common: &Path) -> Vec<String> {
    // git-lfs reads a relative store as inside the clone's own `.git`.
    let common = std::path::absolute(common).unwrap_or_else(|_| common.to_path_buf());
    vec![
        "core.longpaths=true".to_string(),
        format!("lfs.storage={}", common.join("lfs").display()),
    ]
}

#[cfg(unix)]
fn windows_settings(_: &Path) -> Vec<String> {
    Vec::new()
}

/// A live agent that keeps a worktree from being moved, by its description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveAgent {
    /// Its directory is the worktree or inside it.
    Inside(String),
    /// herdr can't say its directory, so it may be in any worktree.
    Unplaced(String),
}

impl LiveAgent {
    fn why_left(&self) -> String {
        match self {
            Self::Inside(agent) => format!("{agent} is working in it"),
            Self::Unplaced(agent) => {
                format!("{agent}, whose directory herdr can't say, may be working in it")
            }
        }
    }
}

/// Finds a live agent that may work in a worktree, or fails when it can't tell.
pub type Occupant<'a> = &'a dyn Fn() -> Result<Option<LiveAgent>>;

fn live_agent(occupant: Option<Occupant>) -> Result<Option<LiveAgent>> {
    occupant.map_or(Ok(None), |ask| {
        ask().context("herdr couldn't say who works in it")
    })
}

/// Fast-forwards the worktree at `path` to origin's `branch` when that is
/// strictly ahead. Never fails: what stops it leaves the worktree as is, with
/// [`why_not_caught_up`] as a warning.
fn catch_up_with_origin(repo: &Path, path: &Path, branch: &str, occupant: Option<Occupant>) {
    if let Some(why) = why_not_caught_up(repo, path, branch, occupant) {
        warn_once(format!(
            "{} left as is, not fast-forwarded to origin/{branch}: {why}",
            path.display()
        ));
    }
}

/// Tries the catch-up, and says why it left the worktree as is: `occupant`
/// finds an agent inside it, before origin is asked or just before the
/// fast-forward, or by then one that may be; it has changes or an operation in
/// progress; origin can't be asked within [`CATCH_UP_TIMEOUT`]; or a git call
/// fails. `None` when it moved, had nothing to catch up to, or has commits
/// origin lacks.
fn why_not_caught_up(
    repo: &Path,
    path: &Path,
    branch: &str,
    occupant: Option<Occupant>,
) -> Option<String> {
    let within = match (live_agent(occupant), remote_timeout()) {
        (Err(e), _) | (_, Err(e)) => return Some(format!("{e:#}")),
        (Ok(Some(agent @ LiveAgent::Inside(_))), _) => return Some(agent.why_left()),
        (Ok(_), Ok(timeout)) => timeout.min(CATCH_UP_TIMEOUT),
    };
    catch_up(repo, path, branch, within, occupant).unwrap_or_else(|e| {
        // The timeout's own hint offers a limit catch-up never waits past.
        Some(match e.downcast_ref::<TimedOut>() {
            Some(_) => format!(
                "origin didn't answer within {}",
                humantime::format_duration(within)
            ),
            None => format!("{e:#}"),
        })
    })
}

/// [`why_not_caught_up`]'s work, with why it left the worktree as is, if it did.
fn catch_up(
    repo: &Path,
    path: &Path,
    branch: &str,
    within: Duration,
    occupant: Option<Occupant>,
) -> Result<Option<String>> {
    if is_clone(repo, path)? {
        return catch_up_clone(repo, path, branch, within, occupant);
    }
    if let Some(op) = operation_in_progress(repo, path)? {
        return Ok(Some(format!("a {op} is in progress")));
    }
    if let Some(sub) = submodule(repo, path)? {
        return Ok(Some(format!("it holds {sub}")));
    }
    if !git_at(
        repo,
        path,
        &["status", "--porcelain", "--ignore-submodules=all"],
    )?
    .is_empty()
    {
        return Ok(Some("it has uncommitted or untracked changes".into()));
    }
    let Some(theirs) = remote_branch_head(repo, branch, within)? else {
        return Ok(None);
    };
    let ours = git_at(repo, path, &["rev-parse", "HEAD"])?
        .trim()
        .to_string();
    if ours == theirs || !is_ancestor(repo, &ours, &theirs)? {
        return Ok(None);
    }
    if let Some(agent) = live_agent(occupant)? {
        return Ok(Some(agent.why_left()));
    }
    git_at(repo, path, &["merge", "--quiet", "--ff-only", &theirs])?;
    Ok(None)
}

/// [`catch_up`] for a clone: origin's head comes from the main checkout's
/// fetch, and the fast-forward runs through [`Borrowed::update`].
fn catch_up_clone(
    repo: &Path,
    path: &Path,
    branch: &str,
    within: Duration,
    occupant: Option<Occupant>,
) -> Result<Option<String>> {
    let clone = Borrowed::new(repo, path)?;
    if let Some(op) = clone.operation() {
        return Ok(Some(format!("a {op} is in progress")));
    }
    if let Some(sub) = clone.submodule()? {
        return Ok(Some(format!("it holds {sub}")));
    }
    if !clone
        .git(&["status", "--porcelain", "--ignore-submodules=all"])?
        .is_empty()
    {
        return Ok(Some("it has uncommitted or untracked changes".into()));
    }
    if clone.branch.as_deref() != Some(branch) {
        return Ok(None);
    }
    let Some(theirs) = remote_branch_head(repo, branch, within)? else {
        return Ok(None);
    };
    let ours = &clone.head;
    if ours == &theirs || !has_commit(repo, ours) || !is_ancestor(repo, ours, &theirs)? {
        return Ok(None);
    }
    if let Some(agent) = live_agent(occupant)? {
        return Ok(Some(agent.why_left()));
    }
    // Into FETCH_HEAD only: the clone's own tracking refs are its member's,
    // and one in the way of origin/<branch> would fail the fetch.
    let tracking = format!("refs/remotes/origin/{branch}");
    let merge = ["merge", "--quiet", "--ff-only", &theirs];
    clone.update(repo, &tracking, &merge)?;
    Ok(None)
}

/// Origin's URL as `repo` has it, a relative local path made absolute so a
/// clone made elsewhere reaches the same remote.
pub(crate) fn origin_url(repo: &Path) -> Result<String> {
    let url = git(repo, &["config", "--get", "remote.origin.url"])?
        .trim()
        .to_string();
    let local = !url.contains(':') && Path::new(&url).is_relative();
    Ok(match local {
        true => std::path::absolute(repo.join(&url))?
            .to_str()
            .context("origin path is not UTF-8")?
            .to_string(),
        false => url,
    })
}

/// The URL `checkout`'s own config gives origin, before any `insteadOf`
/// rewrite. The config is read as data, only when it is a plain file: git
/// run in a member's checkout blocks on a `HEAD` or config made a FIFO.
pub(crate) fn configured_origin(checkout: &Path) -> Result<String> {
    let config = common_dir(checkout)?.join("config");
    let mut text = Vec::new();
    crate::report::plain_file_to_read(&config)
        .and_then(|file| {
            std::io::Read::read_to_end(&mut std::io::Read::take(file, CONFIG_MAX), &mut text)
        })
        .with_context(|| format!("read {}", config.display()))?;
    let url = config_values_in(&text, &["--get", "remote.origin.url"])
        .with_context(|| format!("read {}", config.display()))?;
    Ok(url.trim().to_string())
}

/// Every git this module runs starts here.
fn git_process() -> Command {
    #[cfg(test)]
    testing::GIT_PROCESSES.with(|n| n.set(n.get() + 1));
    #[allow(unused_mut)]
    let mut command = Command::new("git");
    // As in `testing::git`: a detached repack could race a test's copy of .git.
    #[cfg(test)]
    command.args(["-c", "maintenance.auto=false"]);
    command
}

/// git with none of the caller's repo-selecting environment.
fn plain_git(dir: &Path) -> Command {
    let mut command = git_process();
    command.arg("-C").arg(dir);
    for var in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(var);
    }
    command
}

/// git in a clone [`make_clone`] has just made, before any member works in
/// it, or in a gate's, which no member works in: the pinned common dir makes
/// git ignore a planted `commondir` file. `hooks` is the `core.hooksPath`
/// setting it runs with.
fn clone_git(clone: &Path, hooks: &str, args: &[&str]) -> Result<String> {
    let mut command = plain_git(clone);
    command
        .env("GIT_DIR", clone.join(".git"))
        .env("GIT_COMMON_DIR", clone.join(".git"))
        .env("GIT_WORK_TREE", clone)
        .args(["-c", hooks])
        .args(NO_SUBMODULES)
        .args(args);
    output(command, args)
}

/// Whether `path` is a clone [`make_clone`] made for `repo`: a directory with
/// its own `.git`, marked for `repo`, whose origin is `repo`'s. Its config is
/// read as data, never by git working in the clone.
pub(crate) fn is_clone(repo: &Path, path: &Path) -> Result<bool> {
    match marked_clone_origin(repo, path)? {
        Some(origin) => Ok(same_origin(&origin, &origin_url(repo)?)),
        None => Ok(false),
    }
}

/// Why `path` holds a clone made for `repo` whose origin isn't `repo`'s.
fn other_origin(repo: &Path, path: &Path) -> Result<Option<String>> {
    let Some(theirs) = marked_clone_origin(repo, path)? else {
        return Ok(None);
    };
    why_other_origin(repo, &theirs)
}

/// Why a clone whose origin is `theirs` isn't of `repo`'s, if it isn't.
fn why_other_origin(repo: &Path, theirs: &str) -> Result<Option<String>> {
    let ours = origin_url(repo)?;
    if same_origin(theirs, &ours) {
        return Ok(None);
    }
    let of = match theirs {
        "" => "a clone with no origin".to_string(),
        theirs => format!("a clone of {}", crate::private_names::quoted(theirs)),
    };
    Ok(Some(format!(
        "{of}, not of origin {}; once its work is pushed, delete it by hand",
        crate::private_names::quoted(&ours)
    )))
}

/// The origin URL of the clone at `path`, when [`make_clone`] made it for `repo`.
fn marked_clone_origin(repo: &Path, path: &Path) -> Result<Option<String>> {
    Ok(clone_marks(path)?
        .filter(|(marked, _)| same_dir(marked, repo))
        .map(|(_, origin)| origin))
}

/// The origin URL of the clone at `path` when [`make_clone`] made it for a
/// checkout that's gone, as `repo`'s old path is once `repo` moves. One made
/// for another checkout still there is refused.
fn orphaned_clone_origin(repo: &Path, path: &Path) -> Result<Option<String>> {
    let Some((marked, origin)) = clone_marks(path)? else {
        return Ok(None);
    };
    if same_dir(&marked, repo) {
        return Ok(None);
    }
    // A path that can't be checked may still be there.
    if marked.try_exists().unwrap_or(true) {
        bail!(
            "refused: {} is a clone loopherd made for {}, not for {}; \
             once nothing in it is needed, delete it by hand",
            path.display(),
            marked.display(),
            repo.display()
        );
    }
    Ok(Some(origin))
}

/// The main checkout the clone at `path` is marked as made for, and its origin
/// URL, when [`make_clone`] made it.
fn clone_marks(path: &Path) -> Result<Option<(PathBuf, String)>> {
    let is_dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    let config = path.join(".git/config");
    if !is_dir(path) || !is_dir(&path.join(".git")) || !config.is_file() {
        return Ok(None);
    }
    let marked = config_values(&config, &["--get", CLONE_MARKER])?;
    if marked.trim().is_empty() {
        return Ok(None);
    }
    let origin = config_values(&config, &["--get", "remote.origin.url"])?;
    Ok(Some((marked.trim().into(), origin.trim().to_string())))
}

/// Whether two origin URLs name one repo. A remote's scheme, user, default
/// port, the host's case and a `.git` suffix don't count; local paths, with or
/// without `file://`, compare as the directories they resolve to.
fn same_origin(a: &str, b: &str) -> bool {
    match (remote_key(a), remote_key(b)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => same_dir(&local_origin(a), &local_origin(b)),
        _ => false,
    }
}

/// `host[:port]/path` for a remote URL, `None` for a local path.
fn remote_key(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let url = url
        .strip_suffix(".git")
        .unwrap_or(url)
        .trim_end_matches('/');
    let (authority, path, default_port) = match url.split_once("://") {
        Some(("file", _)) => return None,
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            (authority, path, default_port(scheme))
        }
        None => {
            // scp-like `[user@]host:path`; the `:` after a bracketed IPv6 host.
            let colon = url
                .find("]:")
                .map_or_else(|| url.find(':'), |i| Some(i + 1))?;
            let host = &url[..colon];
            // A one-letter "host" is a Windows drive.
            if host.len() < 2 || host.contains(['/', '\\']) {
                return None;
            }
            (host, &url[colon + 1..], None)
        }
    };
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = match host_port.strip_prefix('[') {
        Some(rest) => {
            let (host, after) = rest.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match host_port.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        },
    };
    let port = port
        .filter(|p| !p.is_empty() && Some(*p) != default_port)
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let path = path.trim_start_matches('/');
    Some(format!("{}{port}/{path}", host.to_lowercase()))
}

fn default_port(scheme: &str) -> Option<&'static str> {
    match scheme {
        "ssh" | "git+ssh" | "ssh+git" => Some("22"),
        "https" => Some("443"),
        "http" => Some("80"),
        "git" => Some("9418"),
        _ => None,
    }
}

/// A local origin's directory: `file://[localhost]` and a trailing `/` or
/// `/.git` dropped.
fn local_origin(url: &str) -> PathBuf {
    let url = url.trim();
    let path = match url.strip_prefix("file://") {
        Some(rest) => {
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            // `file:///C:/r` names `C:/r`.
            match rest.as_bytes() {
                [b'/', _, b':', ..] => &rest[1..],
                _ => rest,
            }
        }
        None => url,
    };
    let path = path.trim_end_matches(['/', '\\']);
    let path = path
        .strip_suffix(".git")
        .filter(|p| p.ends_with(['/', '\\']))
        .map_or(path, |p| p.trim_end_matches(['/', '\\']));
    PathBuf::from(path)
}

/// The branch a clone's HEAD names, read from the file, or `None` when detached.
fn clone_branch(clone: &Path) -> Result<Option<String>> {
    let head = std::fs::read_to_string(clone.join(".git/HEAD"))
        .with_context(|| format!("read {}'s HEAD", clone.display()))?;
    Ok(head
        .trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_string))
}

/// What [`remove_if_merged`] did with a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    Removed,
    /// Its path is free, but the copy moved aside to delete wouldn't go: the warning names it.
    MovedAside(String),
    Kept(String),
}

/// Removes the clone or linked worktree at `path` when it's clean, with no
/// ignored files outside build directories, no rebase, merge or bisect in
/// progress, and either detached or merged into origin's default branch, then
/// deletes a linked worktree's branch. Never forces. A clone instead needs
/// each ref merged into the base or held by the main checkout or origin.
pub fn remove_if_merged(repo: &Path, path: &Path) -> Result<Removal> {
    if is_clone(repo, path)? {
        let clone = Borrowed::new(repo, path)?;
        if let Some(op) = clone.operation() {
            return Ok(Removal::Kept(format!("{op} in progress")));
        }
        if let Some(reason) = clone.unclean()? {
            return Ok(Removal::Kept(with_submodule_hint(reason, DELETE_CLONE)));
        }
        if let Some(reason) = clone.unmerged(repo)? {
            return Ok(Removal::Kept(reason));
        }
        return match remove_clone(path).map_err(anyhow::Error::downcast::<Held>) {
            Ok(None) => Ok(Removal::Removed),
            Ok(Some(left)) => Ok(Removal::MovedAside(left)),
            Err(Ok(Held(reason))) => Ok(Removal::Kept(reason)),
            Err(Err(e)) => Err(e),
        };
    }
    let path_str = path.to_str().context("worktree path is not UTF-8")?;
    if let Some(why) = other_origin(repo, path)? {
        return Ok(Removal::Kept(why));
    }
    if !is_linked_worktree(repo, path)? {
        let reason = format!("not a clone or linked worktree of {}", repo.display());
        return Ok(Removal::Kept(reason));
    }
    if let Some(op) = operation_in_progress(repo, path)? {
        return Ok(Removal::Kept(format!("{op} in progress")));
    }
    if let Some(reason) = unclean(repo, path)? {
        return Ok(Removal::Kept(with_submodule_hint(reason, REMOVE_WORKTREE)));
    }
    let head = git_at(repo, path, &["rev-parse", "HEAD"])?
        .trim()
        .to_string();
    let branch = checked_out_branch(repo, path)?;
    if let Some(branch) = &branch
        && let Some(reason) = unmerged(repo, branch, &head)?
    {
        return Ok(Removal::Kept(reason));
    }
    git(repo, &["worktree", "remove", path_str])?;
    if let Some(branch) = &branch {
        delete_branch(repo, branch, &head)?;
    }
    Ok(Removal::Removed)
}

const DELETE_CLONE: &str = "delete it by hand";
const REMOVE_WORKTREE: &str = "run git worktree remove --force on it";

/// `reason`, and when it's a held submodule, how the human removes the tree.
fn with_submodule_hint(reason: String, how: &str) -> String {
    match reason == HOLDS_SUBMODULE {
        true => format!("{reason}; once its work is pushed, {how}"),
        false => reason,
    }
}

/// What [`remove_if_gone`] did with a worktree whose directory is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gone {
    /// git doesn't list it either.
    Unlisted,
    /// Its git record was removed; `kept_branch` names a branch left in place
    /// and why.
    Removed {
        kept_branch: Option<(String, String)>,
    },
    /// The directory couldn't be checked, so it was left alone.
    Unchecked(String),
    /// git has it locked, so its record and branch were left alone.
    Locked { reason: Option<String> },
}

/// When the directory at `path` is missing, removes `repo`'s record of it and
/// deletes its branch if merged into origin's default branch. `None` when the
/// directory is there.
pub fn remove_if_gone(repo: &Path, path: &Path) -> Result<Option<Gone>> {
    match path.symlink_metadata() {
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Ok(Some(Gone::Unchecked(format!("cannot check it: {e}")))),
    }
    let Some(entry) = listed_worktree(repo, path)? else {
        return Ok(Some(Gone::Unlisted));
    };
    if let Some(reason) = entry.locked {
        return Ok(Some(Gone::Locked { reason }));
    }
    // Decide on the branch first: a failed fetch must leave the record for a rerun.
    let kept_branch = match &entry.branch {
        Some(branch) => unmerged(repo, branch, &entry.head)?.map(|r| (branch.clone(), r)),
        None => None,
    };
    // Unlike `worktree prune`, this touches only this record and refuses a locked one.
    git(repo, &["worktree", "remove", &entry.path])?;
    if let (Some(branch), None) = (&entry.branch, &kept_branch) {
        delete_branch(repo, branch, &entry.head)?;
    }
    Ok(Some(Gone::Removed { kept_branch }))
}

/// What [`plan_clear`] does with a branch, and worktrees, a member leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// Remove them, unless they hold changes not all in the base.
    Clear,
    /// Leave them for the next member to start from.
    Keep,
    /// Remove them even with changes not all in the base.
    Drop,
}

/// What [`plan_clear`] would do with a member's checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// There is no worktree, local branch or origin branch to clear.
    Absent,
    /// There is nothing local, no tracking ref says origin has the branch,
    /// and origin couldn't be asked, for this reason.
    Unchecked(String),
    /// Leave them, as [`Fate::Keep`] asked: a worktree or local branch
    /// when `local`, origin's branch (as last fetched) when `remote`.
    Kept { local: bool, remote: bool },
    /// Remove them, local steps first: see [`Clearing`].
    Clear(Clearing),
    /// Change nothing: they hold `count` commits not on `base`.
    Ahead { count: usize, base: String },
    /// Change nothing: a worktree has work that isn't committed.
    Dirty(String),
    /// Change nothing: something else is on it or in the way, a worktree holds
    /// a submodule, or git couldn't tell whether its changes are all in the
    /// base.
    Taken(String),
}

/// The worktrees, local branch and origin branch [`plan_clear`] found to
/// remove, each at the head it counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clearing {
    repo: PathBuf,
    branch: Option<String>,
    pub worktrees: Vec<(PathBuf, String)>,
    pub head: Option<String>,
    pub remote: Option<String>,
    /// Commits on neither `base` nor any other origin branch.
    pub dropped: usize,
    pub base: String,
}

impl Clearing {
    /// Removes the clones and worktrees, then the local branch, leaving origin
    /// alone. A clone that changed since it was planned is left, failing. The
    /// warnings, or the error, name moved-aside copies that wouldn't delete.
    pub fn remove_local(&self) -> Result<Vec<String>> {
        let mut left = vec![];
        naming_left(self.remove_local_naming(&mut left), &left)?;
        Ok(left)
    }

    fn remove_local_naming(&self, left: &mut Vec<String>) -> Result<()> {
        for (path, planned) in &self.worktrees {
            if is_clone(&self.repo, path)? {
                let clone = Borrowed::new(&self.repo, path)?;
                if &clone.head != planned {
                    bail!(
                        "{} moved to {} since it was checked",
                        path.display(),
                        clone.head
                    );
                }
                if let Some(why) = clone.operation().map(|op| format!("a {op} in progress")) {
                    bail!("{} now has {why}", path.display());
                }
                if let Some(why) = clone.unclean()? {
                    bail!("{} now has {why}", path.display());
                }
                left.extend(
                    remove_clone(path).with_context(|| format!("remove {}", path.display()))?,
                );
                continue;
            }
            let path = path.to_str().context("worktree path is not UTF-8")?;
            git(&self.repo, &["worktree", "remove", path])?;
        }
        if let (Some(branch), Some(head)) = (&self.branch, &self.head) {
            delete_branch(&self.repo, branch, head)?;
        }
        Ok(())
    }

    /// Deletes origin's branch, unless it moved past [`Clearing::remote`].
    pub fn delete_remote(&self) -> Result<RemoteDelete> {
        let (Some(branch), Some(head)) = (&self.branch, &self.remote) else {
            return Ok(RemoteDelete::Deleted);
        };
        let lease = format!("--force-with-lease=refs/heads/{branch}:{head}");
        let refspec = format!(":refs/heads/{branch}");
        // Neither NO_HOOKS nor --no-verify: the repo's pre-push hooks get a say
        // in deletes too (D59).
        let push = ["push", "--quiet", &lease, "origin", &refspec];
        let mut command = PinnedGit::new(&self.repo)?.command_with_hooks(&self.repo)?;
        command.args(push);
        match run_remote(&self.repo, command, &push, remote_timeout()?) {
            Ok(_) => Ok(RemoteDelete::Deleted),
            Err(e) if lease_refused(&e) => Ok(RemoteDelete::Moved),
            Err(e) if push_refused(&e) => {
                Err(e.context("the push was refused, perhaps by a pre-push hook"))
            }
            Err(e) if e.is::<TimedOut>() => {
                Err(e.context("origin didn't answer, or a pre-push hook took too long"))
            }
            Err(e) => Err(e),
        }
    }
}

/// What [`Clearing::delete_remote`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDelete {
    Deleted,
    /// Origin kept the branch: it moved since it was counted, so the lease refused.
    Moved,
}

/// Whether git got as far as refusing the ref update, as a pre-push hook or
/// origin's own rules do, rather than failing to reach origin.
fn push_refused(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RemoteFailed>()
        .is_some_and(|failed| failed.printed("failed to push some refs"))
}

fn lease_refused(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RemoteFailed>()
        .is_some_and(|failed| failed.printed("(stale info)"))
}

/// Plans clearing the worktree at `worktree`, the one at the path
/// [`ensure_worktree`] makes for `branch`, the local `branch`, and origin's
/// `branch`, per `fate`, so [`ensure_worktree`] next makes them afresh,
/// changing nothing. `in_use` names the live member using a worktree. Never
/// plans removing a worktree with changes, mid-operation or locked, nor
/// touching the main checkout, one in use, another worktree on the branch,
/// or origin's default branch, whatever the fate, nor a clone holding another
/// ref on no commit, or with commits only it holds, nor a clone made for `repo` whose
/// origin is another repo's. [`Fate::Keep`] never asks origin.
pub fn plan_clear(
    repo: &Path,
    worktree: Option<&Path>,
    branch: Option<&str>,
    fate: Fate,
    in_use: &dyn Fn(&Path) -> Option<String>,
) -> Result<Plan> {
    let branch_head = match branch {
        Some(b) => git(repo, &["rev-parse", "--verify", &format!("refs/heads/{b}")])
            .ok()
            .map(|h| h.trim().to_string()),
        None => None,
    };
    let spawn_path = branch.map(|b| worktree_path(repo, b));
    let ours = |path: &Path| {
        worktree
            .into_iter()
            .chain(spawn_path.as_deref())
            .any(|p| same_dir(p, path))
    };
    if let Some(b) = branch
        && let Some(path) = find_worktree(repo, b)?
        && !ours(&path)
    {
        let shown = crate::private_names::path(&path);
        return Ok(Plan::Taken(match listed_worktree(repo, &path)? {
            None => format!("{b} is checked out in the main checkout {shown}"),
            Some(_) => format!("{b} is checked out in {shown}, a worktree loopherd didn't make"),
        }));
    }
    let mut worktrees: Vec<ListedWorktree> = vec![];
    for path in worktree.iter().copied().chain(spawn_path.as_deref()) {
        if worktrees.iter().any(|w| same_dir(Path::new(&w.path), path)) {
            continue;
        }
        let listed = match listed_worktree(repo, path)? {
            None if is_clone(repo, path)? => {
                let clone = Borrowed::new(repo, path)?;
                Some(ListedWorktree {
                    path: path.to_str().context("worktree path is not UTF-8")?.into(),
                    head: clone.head.clone(),
                    branch: clone.branch.clone(),
                    locked: None,
                    clone: Some(clone),
                })
            }
            listed => listed,
        };
        let Some(listed) = listed else {
            if let Some(why) = other_origin(repo, path)? {
                return Ok(Plan::Taken(format!("{} is {why}", path.display())));
            }
            let in_the_way = std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_some());
            if Some(path) == spawn_path.as_deref() && in_the_way {
                return Ok(Plan::Taken(format!(
                    "{} is in the way and isn't a clone or worktree of {}",
                    path.display(),
                    repo.display()
                )));
            }
            continue;
        };
        if let Some(user) = in_use(path) {
            return Ok(Plan::Taken(format!(
                "{} is in use by {}",
                path.display(),
                crate::private_names::member(&user)
            )));
        }
        worktrees.push(listed);
    }
    let local = !worktrees.is_empty() || branch_head.is_some();
    if fate == Fate::Keep {
        let elsewhere = worktrees
            .iter()
            .find(|w| w.branch.as_deref() != branch && Path::new(&w.path).exists());
        if let (Some(b), Some(w)) = (branch, elsewhere) {
            return Ok(Plan::Taken(format!(
                "{} isn't on {b}, so the new member can't start there; \
                 rerun without --keep-branch to clear it",
                w.path
            )));
        }
        // ensure_worktree fetches, then starts from this tracking ref; a fetch never prunes
        // it, so it already tells whether there's one to start from.
        let remote = branch.is_some_and(|b| has_ref(repo, &format!("refs/remotes/origin/{b}")));
        return Ok(match local || remote {
            true => Plan::Kept { local, remote },
            false => Plan::Absent,
        });
    }
    let remote_head = match (branch, local) {
        (None, _) => None,
        (Some(b), true) => remote_branch_head(repo, b, remote_timeout()?)?,
        (Some(b), false) => match remote_timeout().and_then(|t| remote_branch_head(repo, b, t)) {
            Ok(head) => head,
            // A refused delete leaves this tracking ref, so its branch may still be on origin.
            Err(e) if has_ref(repo, &format!("refs/remotes/origin/{b}")) => {
                return Ok(Plan::Taken(format!(
                    "can't ask origin for origin/{b} ({e:#}), and it was there when last \
                     fetched; rerun once origin answers, or pass --keep-branch to start the \
                     new member from it"
                )));
            }
            Err(e) => return Ok(Plan::Unchecked(format!("{e:#}"))),
        },
    };
    if !local && remote_head.is_none() {
        return Ok(Plan::Absent);
    }
    for w in &worktrees {
        let path = Path::new(&w.path);
        if let Some(reason) = &w.locked {
            let why = reason
                .as_deref()
                .map(|r| format!(" ({})", crate::private_names::quoted(r)))
                .unwrap_or_default();
            return Ok(Plan::Taken(format!("{} is locked{why}", w.path)));
        }
        if !path.exists() {
            continue;
        }
        let (op, unclean, how) = match &w.clone {
            Some(clone) => (clone.operation(), clone.unclean()?, DELETE_CLONE),
            None => (
                operation_in_progress(repo, path)?,
                unclean(repo, path)?,
                REMOVE_WORKTREE,
            ),
        };
        if let Some(op) = op {
            return Ok(Plan::Dirty(format!("{} has a {op} in progress", w.path)));
        }
        if let Some(reason) = unclean {
            let stuck = reason == HOLDS_SUBMODULE;
            let why = format!("{} has {}", w.path, with_submodule_hint(reason, how));
            return Ok(match stuck {
                true => Plan::Taken(why),
                false => Plan::Dirty(why),
            });
        }
    }
    fetch(repo)?;
    let base = default_branch(repo)?;
    if let Some(b) = branch
        && base.strip_prefix("origin/") == Some(b)
    {
        return Ok(Plan::Taken(format!(
            "{b} is origin's default branch, which release never deletes; \
             pass --keep-branch to release it without clearing"
        )));
    }
    let clones: Vec<&Borrowed> = worktrees.iter().filter_map(|w| w.clone.as_ref()).collect();
    let mut clone_heads = vec![];
    let mut on_no_commit = false;
    let mut origin_tips = None;
    for clone in &clones {
        clone_heads.extend(clone.branch_heads()?.into_iter().map(|(_, head)| head));
        // A tag or note another branch holds stays safe, so only the rest can
        // be ahead; checking each would cost gits per tag.
        let unheld = clone.unheld(repo, clone.other_refs()?, &[], branch, &mut origin_tips)?;
        for (_, commit) in unheld {
            match commit {
                Some(commit) => clone_heads.push(commit),
                None => on_no_commit = true,
            }
        }
    }
    let objects: Vec<PathBuf> = clones
        .iter()
        .map(|c| c.clone.join(".git/objects"))
        .collect();
    let heads: Vec<&str> = worktrees
        .iter()
        .map(|w| w.head.as_str())
        .chain(branch_head.as_deref())
        .chain(remote_head.as_deref())
        .chain(clone_heads.iter().map(String::as_str))
        .filter(|h| !h.is_empty())
        .collect();
    let count = |heads: &[&str], not: &[&str]| -> Result<usize> {
        let mut args = vec!["rev-list", "--count"];
        args.extend(heads);
        args.push("--not");
        args.extend(not);
        git_seeing(repo, &objects, &args)?
            .trim()
            .parse()
            .context("git rev-list --count")
    };
    let unpushed = heads.iter().any(|h| !has_commit(repo, h));
    let in_base = match unpushed {
        true => InBase::Not,
        false => all_in(repo, &[], &heads, &base)?,
    };
    let ahead = match in_base {
        InBase::All => 0,
        InBase::Unknown(why) if fate == Fate::Clear => {
            return Ok(Plan::Taken(format!(
                "can't tell whether its changes are all in {base}: {why}"
            )));
        }
        InBase::Not | InBase::Unknown(_) => count(&heads, &[&base])?,
    };
    let mut lost = None;
    if on_no_commit || (ahead > 0 && fate != Fate::Clear) {
        for clone in &clones {
            if let Some(refs) = clone.lost_refs(repo, branch, &base)?.refusal() {
                lost = Some(format!("{} {refs}", clone.clone.display()));
                break;
            }
        }
    }
    if let Some(refusal) = refuse_loss(fate, lost, ahead, &base) {
        return Ok(refusal);
    }
    // Past the refusal above, every other ref a clone holds is safe elsewhere or on the member's own branch.
    let mut own_heads: Vec<String> = worktrees
        .iter()
        .filter(|w| {
            w.clone
                .as_ref()
                .is_none_or(|c| c.branch.as_deref() == branch)
        })
        .map(|w| w.head.clone())
        .chain(branch_head.clone())
        .chain(remote_head.clone())
        .collect();
    for clone in &clones {
        let heads = clone.branch_heads()?.into_iter();
        own_heads.extend(
            heads
                .filter(|(n, _)| Some(n.as_str()) == branch)
                .map(|(_, h)| h),
        );
    }
    own_heads.retain(|h| !h.is_empty());
    let own_heads: Vec<&str> = own_heads.iter().map(String::as_str).collect();
    let dropped = match (ahead, branch) {
        (0, _) => 0,
        (_, None) => count(&own_heads, &[&base])?,
        (_, Some(b)) => {
            let exclude = format!("--exclude=origin/{b}");
            count(&own_heads, &[&base, &exclude, "--remotes=origin"])?
        }
    };
    Ok(Plan::Clear(Clearing {
        repo: repo.to_path_buf(),
        branch: branch.map(str::to_string),
        worktrees: worktrees
            .into_iter()
            .map(|w| (PathBuf::from(w.path), w.head))
            .collect(),
        head: branch_head,
        remote: remote_head,
        dropped,
        base,
    }))
}

/// The head of `branch` on origin, fetched into origin/`branch`, if origin
/// has it. Asks origin directly, since a plain fetch never prunes a
/// tracking ref whose branch was deleted.
fn remote_branch_head(repo: &Path, branch: &str, within: Duration) -> Result<Option<String>> {
    let name = format!("refs/heads/{branch}");
    let listed = remote_git_within(repo, &["ls-remote", "--heads", "origin", &name], within)?;
    if listed.trim().is_empty() {
        return Ok(None);
    }
    let tracking = format!("refs/remotes/origin/{branch}");
    let fetch = ["fetch", "--quiet", "origin", &format!("+{name}:{tracking}")];
    remote_git_retrying_lost_race(repo, &fetch, within)?;
    Ok(Some(
        git(repo, &["rev-parse", &tracking])?.trim().to_string(),
    ))
}

/// Why `branch` at `head` isn't merged into origin's default branch, by merge or
/// squash, if it isn't.
fn unmerged(repo: &Path, branch: &str, head: &str) -> Result<Option<String>> {
    fetch(repo)?;
    let base = default_branch(repo)?;
    let branch = crate::private_names::quoted(branch);
    Ok(match all_in(repo, &[], &[head], &base)? {
        InBase::All => None,
        InBase::Not => Some(format!("{branch}'s changes aren't all in {base}")),
        InBase::Unknown(why) => Some(format!(
            "can't tell whether {branch}'s changes are all in {base}: {why}"
        )),
    })
}

/// Whether every change some heads make is in a base, as [`all_in`] finds.
#[derive(Debug, PartialEq, Eq)]
enum InBase {
    All,
    Not,
    /// git couldn't merge to tell, for this reason.
    Unknown(String),
}

/// Whether every change each of `heads` makes is already in `base`: the head
/// is an ancestor of it, or merging it into `base` leaves `base`'s tree, as
/// after a squash merge. git also reads commits from `objects`, clones' object dirs.
fn all_in(repo: &Path, objects: &[PathBuf], heads: &[&str], base: &str) -> Result<InBase> {
    let base_tree = git(repo, &["rev-parse", &format!("{base}^{{tree}}")])?;
    for head in heads {
        let Some(fork) = merge_base(repo, objects, base, head)? else {
            return Ok(InBase::Not);
        };
        if fork == git_seeing(repo, objects, &["rev-parse", head])?.trim() {
            continue;
        }
        let out = git_seeing_command(repo, objects)?
            .args([
                "-c",
                "merge.renormalize=false",
                // A directory rename could move a path the head added past
                // the driven-path check below.
                "-c",
                "merge.directoryRenames=conflict",
                "merge-tree",
                "--write-tree",
            ])
            .args([base, head])
            .output()
            .context("run git")?;
        let merged_tree = String::from_utf8_lossy(&out.stdout);
        match out.status.code() {
            Some(0) if merged_tree.lines().next() == base_tree.lines().next() => {}
            // Exit 1 is a conflict, whose tree can still equal base's.
            Some(0 | 1) => return Ok(InBase::Not),
            _ => {
                let version = git(repo, &["--version"])?;
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Ok(InBase::Unknown(merge_tree_failure(
                    version.trim(),
                    stderr.trim(),
                )));
            }
        }
        match driven_paths_in_base(repo, objects, &fork, base, head)? {
            InBase::All => {}
            other => return Ok(other),
        }
    }
    Ok(InBase::All)
}

/// Whether `git cherry` finds each of `head`'s commits in `base`, as after a squash
/// whose hunk `base` edited again. Cherry skips merges, so a head with one never is.
fn patches_in(repo: &Path, objects: &[PathBuf], base: &str, head: &str) -> Result<bool> {
    let range = format!("{base}..{head}");
    if !git_seeing(repo, objects, &["rev-list", "--min-parents=2", &range])?
        .trim()
        .is_empty()
    {
        return Ok(false);
    }
    let cherry = git_seeing(repo, objects, &["cherry", base, head])?;
    let mut lines = cherry.lines().peekable();
    Ok(lines.peek().is_some() && lines.all(|line| line.starts_with('-')))
}

/// Why `merge-tree` failed: before git 2.38 it parsed `--write-tree` as a rev.
fn merge_tree_failure(version: &str, stderr: &str) -> String {
    let old_git = stderr.contains("--write-tree");
    let stderr = crate::private_names::quoted(stderr);
    match old_git {
        true => format!(
            "git merge-tree --write-tree, new in git 2.38, failed under {version}: {stderr}"
        ),
        false => format!("git merge-tree failed under {version}: {stderr}"),
    }
}

fn merge_base(repo: &Path, objects: &[PathBuf], a: &str, b: &str) -> Result<Option<String>> {
    let out = git_seeing_command(repo, objects)?
        .args(["merge-base", a, b])
        .output()
        .context("run git")?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().into())),
        Some(1) => Ok(None),
        _ => bail!(
            "git merge-base {a} {b}: {}",
            crate::private_names::output(&out.stderr)
        ),
    }
}

/// Whether each path `head` changed since `fork`, or `base` added after
/// deleting such a path, that a merge driver may merge is the same in `base`
/// and `head`: a driver such as "keep ours" can drop the head's side, even
/// across a rename, and still yield `base`'s tree. Paths stay raw bytes, as
/// git stored them, so attribute patterns match a path that isn't UTF-8.
fn driven_paths_in_base(
    repo: &Path,
    objects: &[PathBuf],
    fork: &str,
    base: &str,
    head: &str,
) -> Result<InBase> {
    let changed = git_seeing_raw(
        repo,
        objects,
        &["diff", "--name-only", "-z", "--no-renames", fork, head],
    )?;
    let mut paths: BTreeSet<&[u8]> = nul_fields(&changed).filter(|p| !p.is_empty()).collect();
    let based = git_seeing_raw(
        repo,
        &[],
        &["diff", "--name-status", "-z", "--no-renames", fork, base],
    )?;
    let based: Vec<&[u8]> = nul_fields(&based).collect();
    let based = based.as_chunks::<2>().0;
    // Any path main added may be where a merge's rename detection moved one
    // the head changed, which diff -M can't be trusted to pair the same way.
    if based
        .iter()
        .any(|[status, path]| *status == b"D" && paths.contains(path))
    {
        paths.extend(based.iter().filter(|[s, _]| *s == b"A").map(|[_, p]| *p));
    }
    if paths.is_empty() {
        return Ok(InBase::All);
    }
    // merge.default picks a driver for exactly the paths with no merge attribute.
    let default_driver = git(repo, &["config", "--get", "merge.default"]).is_ok();
    let attrs;
    let driven: Vec<&[u8]> = if default_driver {
        paths.into_iter().collect()
    } else {
        let input = paths
            .iter()
            .flat_map(|p| p.iter().copied().chain([0]))
            .collect();
        let out = git_fed(repo, repo, &["check-attr", "--stdin", "-z", "merge"], input)?;
        if !out.status.success() {
            let version = git(repo, &["--version"])?;
            return Ok(InBase::Unknown(format!(
                "git check-attr failed under {}: {}",
                version.trim(),
                crate::private_names::output(&out.stderr)
            )));
        }
        attrs = out.stdout;
        let fields: Vec<&[u8]> = nul_fields(&attrs).collect();
        fields
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|[_, _, value]| *value != b"unspecified")
            .map(|[path, _, _]| *path)
            .collect()
    };
    if driven.is_empty() {
        return Ok(InBase::All);
    }
    let differing = git_seeing_raw(
        repo,
        objects,
        &["diff", "--name-only", "-z", "--no-renames", base, head],
    )?;
    let differing: BTreeSet<&[u8]> = nul_fields(&differing).collect();
    Ok(match driven.iter().any(|p| differing.contains(p)) {
        true => InBase::Not,
        false => InBase::All,
    })
}

fn nul_fields(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0)
}

/// Runs git in `dir` with `input` on its stdin. A failed write counts only
/// when git succeeds, since a failing git may stop reading.
fn git_fed(repo: &Path, dir: &Path, args: &[&str], input: Vec<u8>) -> Result<std::process::Output> {
    fed(git_command(repo, dir)?, args, input)
}

fn fed(mut command: Command, args: &[&str], input: Vec<u8>) -> Result<std::process::Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run git")?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    let writer = std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input));
    let out = child.wait_with_output().context("run git")?;
    let written = writer.join().expect("stdin writer panicked");
    if out.status.success() {
        written.context("write to git")?;
    }
    Ok(out)
}

mod aside;
#[cfg(any(windows, test))]
mod held;
#[cfg(windows)]
mod removal;

/// A clone left whole because something still holds it, and what.
#[derive(Debug)]
struct Held(String);

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Held {}

/// Deletes a clone's directory; a symlink at `path` is refused, not followed.
/// On Windows a clone something holds is kept whole, failing with [`Held`].
/// The warning it returns names a moved-aside copy that wouldn't delete.
fn remove_clone(path: &Path) -> Result<Option<String>> {
    #[cfg(windows)]
    return removal::remove(path, aside::remove);
    #[cfg(unix)]
    {
        std::fs::remove_dir_all(path)
            .with_context(|| format!("remove {}", crate::private_names::path(path)))?;
        Ok(None)
    }
}

/// `result`, whose error also names the moved-aside copies `left` before it.
fn naming_left<T>(result: Result<T>, left: &[String]) -> Result<T> {
    match left {
        [] => result,
        left => result.with_context(|| format!("{}. Then it failed", left.join("; "))),
    }
}

/// Moves what's at `path` aside and deletes it there, so `path` is free even
/// when the delete fails, returning a warning naming what's left. On Windows a
/// folder something holds is kept whole, failing with [`Held`].
fn set_aside(path: &Path) -> Result<Option<String>> {
    #[cfg(windows)]
    return removal::remove(path, aside::remove);
    #[cfg(unix)]
    {
        let moved = aside::free_name(path);
        std::fs::rename(path, &moved)
            .with_context(|| format!("remove {}", crate::private_names::path(path)))?;
        Ok(aside::delete(path, &moved, &[], aside::remove, |e| {
            e.to_string()
        }))
    }
}

/// The heads of `branch` and of origin's `branch` in `clone`, read from its
/// ref files and `packed-refs` without running git there: its member can plant
/// a config, symlink or FIFO in its `.git`. A linked worktree, whose `.git` is
/// a file, has none of its own; nor has a clone in the reftable ref format,
/// whose refs this doesn't read (D293).
pub fn clone_heads(clone: &Path, branch: &str) -> Vec<String> {
    let git = clone.join(".git");
    let is_dir = git.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    if !is_dir
        || branch
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.'))
    {
        return vec![];
    }
    let names = [
        format!("refs/heads/{branch}"),
        format!("refs/remotes/origin/{branch}"),
    ];
    let mut packed = packed_heads(&git.join("packed-refs"), &names);
    names
        .iter()
        .zip(packed.iter_mut())
        .filter_map(|(name, in_packed)| {
            let mut text = String::new();
            let file = crate::report::plain_file_to_read(&git.join(name)).ok();
            let loose = file
                .and_then(|file| {
                    std::io::Read::read_to_string(
                        &mut std::io::Read::take(file, 1 << 10),
                        &mut text,
                    )
                    .ok()
                })
                .map(|_| text.trim().to_string());
            loose.or_else(|| in_packed.take())
        })
        .filter(|head| head.len() >= 40 && head.chars().all(|c| c.is_ascii_hexdigit()))
        .collect()
}

/// The head `packed` gives each of `names`, read a line at a time, so neither
/// its size nor a line that isn't UTF-8 hides another line's ref.
fn packed_heads(packed: &Path, names: &[String]) -> Vec<Option<String>> {
    const LINE_MAX: u64 = 1 << 12;
    let mut heads = vec![None; names.len()];
    let Ok(file) = crate::report::plain_file_to_read(packed) else {
        return heads;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = std::io::BufRead::read_until(
            &mut std::io::Read::take(&mut reader, LINE_MAX),
            b'\n',
            &mut line,
        );
        if !matches!(read, Ok(1..)) {
            return heads;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let Some((head, name)) = text.trim_end().split_once(' ') else {
            continue;
        };
        if let Some(i) = names.iter().position(|n| n == name) {
            heads[i].get_or_insert_with(|| head.to_string());
        }
    }
}

/// The refusal over the refs a clone would lose, if any, else [`Fate::Clear`]'s
/// over commits not on `base`, which it never deletes.
fn refuse_loss(fate: Fate, lost: Option<String>, ahead: usize, base: &str) -> Option<Plan> {
    match lost {
        Some(why) => Some(Plan::Taken(why)),
        None if ahead > 0 && fate == Fate::Clear => Some(Plan::Ahead {
            count: ahead,
            base: base.into(),
        }),
        None => None,
    }
}

const NOT_HELD: &str = "neither the main checkout nor origin holds";

/// What a clone's detached HEAD is called among its refs; no ref's name has a space.
const DETACHED_HEAD: &str = "its detached HEAD";

/// The refs removing a clone would lose.
#[derive(Default)]
struct LostRefs {
    detached_head: bool,
    on_commits: Vec<String>,
    on_no_commit: Vec<String>,
}

impl LostRefs {
    /// What the clone holds, for a sentence starting with its path, with how
    /// to resolve each kind of ref; `None` when nothing would be lost.
    fn refusal(&self) -> Option<String> {
        let unpushed = "with commits nothing else on origin holds";
        let mut kinds = vec![];
        if self.detached_head {
            kinds.push(format!(
                "also holds {DETACHED_HEAD}, {unpushed}; check out a branch at it, or push it"
            ));
        }
        if !self.on_commits.is_empty() {
            let names = refs_named(&self.on_commits);
            kinds.push(format!(
                "also holds {names}, {unpushed}; push or delete them"
            ));
        }
        if !self.on_no_commit.is_empty() {
            let names = refs_named(&self.on_no_commit);
            kinds.push(format!("also holds {names}, on no commit; delete them"));
        }
        (!kinds.is_empty()).then(|| format!("{}, then rerun", kinds.join(". It ")))
    }
}

/// A ref git named, or [`DETACHED_HEAD`], as a message shows it.
fn ref_named(name: &str) -> std::borrow::Cow<'_, str> {
    match name {
        DETACHED_HEAD => name.into(),
        name => crate::private_names::quoted(name),
    }
}

fn refs_named(refs: &[String]) -> String {
    let named = |name: &String| ref_named(name).into_owned();
    crate::init::and_list(&refs.iter().map(named).collect::<Vec<_>>())
}

/// A clone's state, read by git through a git dir loopherd makes: copies of
/// the clone's HEAD, branches and index, its objects borrowed read-only. The
/// clone's own config, hooks and `commondir`, which its member can write,
/// never steer that git.
struct Borrowed {
    dir: tempfile::TempDir,
    clone: PathBuf,
    head: String,
    branch: Option<String>,
}

impl Borrowed {
    /// Borrows `clone`, a clone of `repo`, whose objects it can also read.
    fn new(repo: &Path, clone: &Path) -> Result<Borrowed> {
        refuse_marked_clone(repo)?;
        let dir = tempfile::tempdir().context("make a git dir to read a clone through")?;
        let own = clone.join(".git");
        for file in ["HEAD", "packed-refs", "index", "info/exclude"] {
            copy_regular(&own.join(file), &dir.path().join(file))?;
        }
        copy_tree(&own.join("refs"), &dir.path().join("refs"))?;
        std::fs::create_dir_all(dir.path().join("objects/info"))?;
        let objects = [own.join("objects"), common_dir(repo)?.join("objects")];
        let alternates: Vec<String> = objects
            .iter()
            .map(|o| std::path::absolute(o).map(|o| o.display().to_string()))
            .collect::<std::io::Result<_>>()?;
        std::fs::write(
            dir.path().join("objects/info/alternates"),
            alternates.join("\n") + "\n",
        )?;
        let mut config = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n".to_string();
        for (key, value) in filesystem_settings(&own)? {
            config.push_str(&format!("\t{key} = {value}\n"));
        }
        let file = dir.path().join("config");
        std::fs::write(&file, config)?;
        // What make_clone wrote into the clone's own config, for LFS and
        // Windows paths; a later lfs.storage replaces the clone's own store.
        let lfs = std::path::absolute(clone.join(".git/lfs"))?;
        let mut settings = vec![
            format!("remote.origin.url={}", origin_url(repo)?),
            format!("lfs.storage={}", lfs.display()),
        ];
        settings.extend(windows_settings(&common_dir(repo)?));
        for setting in &settings {
            let (key, value) = setting.split_once('=').context("a setting has a value")?;
            config_values(&file, &[key, value])?;
        }
        for (key, value) in carried_to_clones(repo) {
            config_values(&file, &["--add", &key, &value])?;
        }
        let mut borrowed = Borrowed {
            dir,
            clone: clone.to_path_buf(),
            head: String::new(),
            branch: clone_branch(clone)?,
        };
        borrowed.head = borrowed
            .git(&["rev-parse", "--verify", "HEAD"])?
            .trim()
            .to_string();
        Ok(borrowed)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let mut command = self.command()?;
        command.args(args);
        output(command, args)
    }

    fn command(&self) -> Result<Command> {
        let mut command = plain_git(&self.clone);
        command
            .env("GIT_DIR", self.dir.path())
            .env("GIT_WORK_TREE", &self.clone)
            .env("GIT_OPTIONAL_LOCKS", "0")
            // A gc here would see none of the clone's reflogs, and prune what
            // only they reach.
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(["-c", "core.fsmonitor=false"])
            .args(NO_HOOKS)
            .args(NO_SUBMODULES);
        Ok(command)
    }

    /// Fetches `refspec` from the main checkout into the clone, then runs
    /// `step` on its work tree, and writes the index, HEAD and refs that moved
    /// back into the clone, holding git's locks on them from before the step.
    /// A lock already there is named, since one a killed loopherd left stays.
    fn update(&self, repo: &Path, refspec: &str, step: &[&str]) -> Result<()> {
        let own = self.clone.join(".git");
        for dir in [own.clone(), own.join("objects")] {
            if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                bail!("{} isn't a directory", dir.display());
            }
        }
        let mut files = vec!["index".to_string(), "HEAD".to_string()];
        files.extend(refspec.split_once(':').map(|(_, into)| into.to_string()));
        files.extend(self.branch.as_ref().map(|b| format!("refs/heads/{b}")));
        let locked = Lock::held(&own, &files);
        if !locked.is_empty() {
            let locked: Vec<String> = locked.iter().map(|l| l.display().to_string()).collect();
            bail!(
                "{} exist: a git working in it holds them, or one interrupted \
                 left them; once no git runs there, delete them",
                locked.join(", ")
            );
        }
        // The fetch writes to the clone's own store; with the main checkout's
        // as an alternate it would find every object there and copy none.
        let objects = std::path::absolute(own.join("objects"))?;
        let in_clone = |args: &[&str]| {
            let mut command = self.command()?;
            command.env("GIT_OBJECT_DIRECTORY", &objects).args(args);
            output(command, args)
        };
        let main = repo.to_str().context("repo path is not UTF-8")?;
        // The main checkout's carried protocol.*.allow is for origin; this
        // fetch reads the main checkout itself, by path.
        in_clone(&[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "--no-recurse-submodules",
            main,
            refspec,
        ])?;
        let locks = files
            .iter()
            .map(|file| Lock::take(&own, file))
            .collect::<Result<Vec<_>>>()?;
        let now = Borrowed::new(repo, &self.clone)?;
        let index = |dir: &Path| std::fs::read(dir.join("index")).ok();
        if (&now.head, &now.branch) != (&self.head, &self.branch)
            || index(&own) != index(self.dir.path())
        {
            bail!("{} changed while it was checked", self.clone.display());
        }
        in_clone(step)?;
        for (lock, file) in locks.into_iter().zip(&files) {
            let content = match file.starts_with("refs/") {
                true => {
                    format!("{}\n", self.git(&["rev-parse", "--verify", file])?.trim()).into_bytes()
                }
                false => std::fs::read(self.dir.path().join(file))?,
            };
            lock.commit(&content)?;
        }
        Ok(())
    }

    /// The operation git left part way in the clone, if any.
    fn operation(&self) -> Option<&'static str> {
        let own = self.clone.join(".git");
        IN_PROGRESS
            .iter()
            .find(|(marker, _)| own.join(marker).exists())
            .map(|(_, op)| *op)
    }

    /// Why the clone holds a submodule: a git dir under `.git/modules` or a
    /// gitlink in its index. Either repo's config is its member's to write.
    fn submodule(&self) -> Result<Option<String>> {
        let index = self.git(&["ls-files", "--stage", "-z"])?;
        let held = gitlinks(&index).next().is_some() || self.clone.join(".git/modules").exists();
        Ok(held.then(|| HOLDS_SUBMODULE.into()))
    }

    /// [`unclean`] for the clone, where a stash also counts, since it goes
    /// with the clone. A submodule's git dir is the member's to
    /// write, so git never enters one, and a clone holding one is never clean.
    fn unclean(&self) -> Result<Option<String>> {
        if self.has_ref("refs/stash")? {
            return Ok(Some("a stash".into()));
        }
        if let Some(sub) = self.submodule()? {
            return Ok(Some(sub));
        }
        let status = self.git(&[
            "status",
            "--porcelain",
            "-z",
            "--ignored=matching",
            "--ignore-submodules=all",
        ])?;
        Ok(unclean_in(&status))
    }

    /// Why the clone holds a branch, the checked-out one first, or another
    /// ref, that removing the clone would lose: its changes aren't in origin's
    /// default branch and neither the main checkout nor origin holds it.
    fn unmerged(&self, repo: &Path) -> Result<Option<String>> {
        let mut branches = self.branch_heads()?;
        branches.sort_by_key(|(name, _)| Some(name) != self.branch.as_ref());
        if self.branch.is_none() {
            branches.push((DETACHED_HEAD.into(), self.head.clone()));
        }
        fetch(repo)?;
        let base = default_branch(repo)?;
        let mut origin_tips = None;
        for (branch, head) in branches {
            // A head the main checkout lacks may be a squash-merged branch origin has since deleted.
            let objects = match has_commit(repo, &head) {
                true => vec![],
                false => vec![self.objects()?],
            };
            let in_base = all_in(repo, &objects, &[&head], &base)?;
            if in_base == InBase::All {
                continue;
            }
            let held = self
                .unheld(
                    repo,
                    vec![(branch.clone(), head.clone())],
                    &[],
                    None,
                    &mut origin_tips,
                )?
                .is_empty();
            match in_base {
                _ if held => {}
                InBase::Unknown(why) => {
                    let branch = ref_named(&branch);
                    return Ok(Some(format!(
                        "can't tell whether {branch}'s changes are all in {base}: {why}"
                    )));
                }
                _ if patches_in(repo, &objects, &base, &head)? => {}
                _ => {
                    let branch = ref_named(&branch);
                    return Ok(Some(format!("{branch}'s changes aren't all in {base}")));
                }
            }
        }
        let unheld = self.unheld(repo, self.other_refs()?, &[], None, &mut origin_tips)?;
        Ok(unheld.first().map(|(name, commit)| match commit {
            Some(_) => format!("{} is on commits {NOT_HELD}", ref_named(name)),
            None => format!(
                "{} is on no commit, so only deleting it lets the clone go",
                ref_named(name)
            ),
        }))
    }

    fn objects(&self) -> Result<PathBuf> {
        Ok(std::path::absolute(self.clone.join(".git/objects"))?)
    }

    /// Those of `refs`, each named with its object, that no ref of the main
    /// checkout, commit in `holders` or branch or tag origin lists holds, with
    /// the commit each is on, counting neither the main checkout's nor origin's
    /// `except` branch. A ref on no commit, or on one git can't find, is never
    /// held. A fixed number of gits checks any number of refs; origin is asked
    /// once, filling `origin_tips`, and only when needed.
    fn unheld(
        &self,
        repo: &Path,
        refs: Vec<(String, String)>,
        holders: &[String],
        except: Option<&str>,
        origin_tips: &mut Option<Vec<(String, String)>>,
    ) -> Result<Vec<(String, Option<String>)>> {
        let refs = self.peeled(repo, refs)?;
        let on_commits = |refs: &[(String, Option<String>)]| refs.iter().any(|(_, c)| c.is_some());
        if !on_commits(&refs) {
            return Ok(refs);
        }
        let excepted = except
            .map(|b| {
                [
                    format!("refs/heads/{b}"),
                    format!("refs/remotes/origin/{b}"),
                ]
            })
            .unwrap_or_default();
        let main_refs = git(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])?;
        let tips: Vec<&str> = main_refs
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, name)| !excepted.iter().any(|e| e == name))
            .map(|(tip, _)| tip)
            .chain(holders.iter().map(String::as_str))
            .collect();
        let refs = self.unreached(repo, refs, &tips)?;
        if !on_commits(&refs) {
            return Ok(refs);
        }
        let tips = match origin_tips {
            Some(tips) => tips,
            None => origin_tips.insert(origin_refs(repo)?),
        };
        let tips: Vec<&str> = tips
            .iter()
            .filter(|(_, name)| Some(name.as_str()) != except)
            .map(|(tip, _)| tip.as_str())
            .collect();
        self.unreached(repo, refs, &tips)
    }

    /// Those of `refs` on no commit, or on one none of `tips` reaches, walking
    /// the clone's objects too. A tip neither repo has is skipped, and so would
    /// be a commit, so each must be one [`Borrowed::peeled`] found.
    fn unreached(
        &self,
        repo: &Path,
        refs: Vec<(String, Option<String>)>,
        tips: &[&str],
    ) -> Result<Vec<(String, Option<String>)>> {
        // Tips go on stdin, past Windows' command-line limit.
        let mut input: String = tips.iter().map(|tip| format!("^{tip}\n")).collect();
        for commit in refs.iter().filter_map(|(_, c)| c.as_ref()) {
            input.push_str(commit);
            input.push('\n');
        }
        let args = ["rev-list", "--ignore-missing", "--stdin"];
        let out = fed(
            git_seeing_command(repo, &[self.objects()?])?,
            &args,
            input.into_bytes(),
        )?;
        if !out.status.success() {
            bail!(
                "git rev-list: {}",
                crate::private_names::output(&out.stderr)
            );
        }
        let listed = String::from_utf8_lossy(&out.stdout);
        let reached_by_none: std::collections::HashSet<&str> = listed.lines().collect();
        Ok(refs
            .into_iter()
            .filter(|(_, c)| c.as_deref().is_none_or(|c| reached_by_none.contains(c)))
            .collect())
    }

    /// The refs besides `branch`, the member's, that removing the clone would
    /// lose: other branches, tags, notes, and a HEAD detached while `branch`
    /// is named, with changes neither the main checkout, origin nor the
    /// member's own branch holds and that aren't in `base`, and those on no commit.
    fn lost_refs(&self, repo: &Path, branch: Option<&str>, base: &str) -> Result<LostRefs> {
        let (own, mut side): (Vec<_>, Vec<_>) = self
            .branch_heads()?
            .into_iter()
            .partition(|(name, _)| Some(name.as_str()) == branch);
        if branch.is_some() && self.branch.is_none() {
            side.push((DETACHED_HEAD.into(), self.head.clone()));
        }
        side.extend(self.other_refs()?);
        let own: Vec<String> = own.into_iter().map(|(_, head)| head).collect();
        let objects = [self.objects()?];
        let mut lost = LostRefs::default();
        for (name, commit) in self.unheld(repo, side, &own, None, &mut None)? {
            match commit {
                None => lost.on_no_commit.push(name),
                Some(c) if all_in(repo, &objects, &[&c], base)? == InBase::All => {}
                Some(_) if name == DETACHED_HEAD => lost.detached_head = true,
                Some(_) => lost.on_commits.push(name),
            }
        }
        Ok(lost)
    }

    fn has_ref(&self, name: &str) -> Result<bool> {
        Ok(!self
            .git(&["for-each-ref", "--format=%(refname)", name])?
            .trim()
            .is_empty())
    }

    /// Each ref besides branches, origin's and the stash, such as a tag or
    /// notes, with the object it's on.
    fn other_refs(&self) -> Result<Vec<(String, String)>> {
        let listed = self.git(&["for-each-ref", "--format=%(refname) %(objectname)"])?;
        let skipped = ["refs/heads/", "refs/remotes/", "refs/stash"];
        Ok(listed
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(name, _)| !skipped.iter().any(|s| name.starts_with(s)))
            .map(|(name, object)| (name.to_string(), object.to_string()))
            .collect())
    }

    /// `refs`, each named with its object, with the commit it peels to, if
    /// it's on one git finds in the main checkout or the clone.
    fn peeled(
        &self,
        repo: &Path,
        refs: Vec<(String, String)>,
    ) -> Result<Vec<(String, Option<String>)>> {
        if refs.is_empty() {
            return Ok(vec![]);
        }
        let input: String = refs
            .iter()
            .map(|(_, object)| format!("{object}^{{commit}}\n"))
            .collect();
        let args = ["cat-file", "--batch-check=%(objectname)"];
        let command = git_seeing_command(repo, &[self.objects()?])?;
        let out = fed(command, &args, input.into_bytes())?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let answers: Vec<&str> = stdout.lines().collect();
        if !out.status.success() || answers.len() != refs.len() {
            bail!(
                "git cat-file answered {} of {} refs: {}",
                answers.len(),
                refs.len(),
                crate::private_names::output(&out.stderr)
            );
        }
        // An object that isn't, or doesn't peel to, a commit is "<line> missing".
        Ok(refs
            .into_iter()
            .zip(answers)
            .map(|((name, _), answer)| {
                let commit = (!answer.ends_with(" missing")).then(|| answer.to_string());
                (name, commit)
            })
            .collect())
    }

    /// Each of the clone's branches with its head.
    fn branch_heads(&self) -> Result<Vec<(String, String)>> {
        let listed = self.git(&[
            "for-each-ref",
            "--format=%(refname:short) %(objectname)",
            "refs/heads",
        ])?;
        Ok(listed
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, head)| (name.to_string(), head.to_string()))
            .collect())
    }
}

/// git's lock on a file in a clone's `.git`: `<file>.lock`, made only where
/// none is, then renamed over the file. Dropped uncommitted, it's removed.
struct Lock {
    file: Option<std::fs::File>,
    path: PathBuf,
    target: PathBuf,
    committed: bool,
}

impl Lock {
    fn take(git_dir: &Path, name: &str) -> Result<Lock> {
        let target = git_dir.join(name);
        let mut dir = git_dir.to_path_buf();
        for part in Path::new(name)
            .parent()
            .into_iter()
            .flat_map(Path::components)
        {
            dir.push(part);
            if dir
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                bail!("{} is a symlink", dir.display());
            }
        }
        std::fs::create_dir_all(&dir)?;
        let path = Lock::path(&target);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("lock {}", target.display()))?;
        Ok(Lock {
            file: Some(file),
            path,
            target,
            committed: false,
        })
    }

    fn path(target: &Path) -> PathBuf {
        PathBuf::from(format!("{}.lock", target.display()))
    }

    /// The locks on `names` in `git_dir` that are already taken.
    fn held(git_dir: &Path, names: &[String]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| Lock::path(&git_dir.join(name)))
            .filter(|lock| lock.symlink_metadata().is_ok())
            .collect()
    }

    fn commit(mut self, content: &[u8]) -> Result<()> {
        use std::io::Write;
        let mut file = self.file.take().context("a lock is committed once")?;
        file.write_all(content)?;
        drop(file);
        std::fs::rename(&self.path, &self.target)
            .with_context(|| format!("write {}", self.target.display()))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// How git reads the filesystem `git_dir` is on, as `git init` probes it
/// there. A clone's own answer is its member's to change, and the main
/// checkout's is for the main checkout's filesystem. A key init leaves out
/// gets git's default, so no global or system config stands in for the probe.
fn filesystem_settings(git_dir: &Path) -> Result<Vec<(String, String)>> {
    if !git_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        bail!("{} isn't a directory", git_dir.display());
    }
    let probe = tempfile::tempdir_in(git_dir)
        .with_context(|| format!("make a dir to probe {}'s filesystem", git_dir.display()))?;
    let args = ["init", "--quiet", "--template=", "."];
    let mut command = plain_git(probe.path());
    command.args(args);
    output(command, &args)?;
    let probed = config_values(
        &probe.path().join(".git/config"),
        &[
            "--bool",
            "--get-regexp",
            r"^core\.(filemode|symlinks|ignorecase|precomposeunicode)$",
        ],
    )?;
    let probed: Vec<(&str, &str)> = probed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(key, value)| (&key["core.".len()..], value))
        .collect();
    let defaults = [
        ("filemode", "true"),
        ("symlinks", "true"),
        ("ignorecase", "false"),
        ("precomposeunicode", "false"),
    ];
    Ok(defaults
        .into_iter()
        .map(|(key, default)| {
            let value = probed
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(default, |(_, v)| v);
            (key.to_string(), value.to_string())
        })
        .collect())
}

/// Copies `from` to `to` when it's a regular file; skips a symlink or a missing one.
fn copy_regular(from: &Path, to: &Path) -> Result<()> {
    match from.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(to, std::fs::read(from)?)
                .with_context(|| format!("copy {}", crate::private_names::path(from)))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("read {}", crate::private_names::path(from))),
    }
}

/// [`copy_regular`] for every file under `from`, not following symlinks.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("read {}", crate::private_names::path(from)));
        }
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let to = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else {
            copy_regular(&entry.path(), &to)?;
        }
    }
    Ok(())
}

fn delete_branch(repo: &Path, branch: &str, head: &str) -> Result<()> {
    // `branch -d` judges against the checkout's HEAD, which may lag origin;
    // callers check merging, and the old value guards the delete.
    git(
        repo,
        &["update-ref", "-d", &format!("refs/heads/{branch}"), head],
    )?;
    Ok(())
}

struct ListedWorktree {
    path: String,
    head: String,
    branch: Option<String>,
    /// `Some` when locked, holding git's reason if it has one.
    locked: Option<Option<String>>,
    /// Set for a clone rather than a linked worktree.
    clone: Option<Borrowed>,
}

/// `repo`'s linked worktree entry at `path`, which may no longer exist.
fn listed_worktree(repo: &Path, path: &Path) -> Result<Option<ListedWorktree>> {
    let list = git(repo, &["worktree", "list", "--porcelain"])?;
    for block in list.split("\n\n").skip(1) {
        let mut lines = block.lines();
        let Some(listed) = lines.next().and_then(|l| l.strip_prefix("worktree ")) else {
            continue;
        };
        if !same_dir(Path::new(listed), path) {
            continue;
        }
        let mut entry = ListedWorktree {
            path: listed.into(),
            head: String::new(),
            branch: None,
            locked: None,
            clone: None,
        };
        for line in lines {
            if let Some(head) = line.strip_prefix("HEAD ") {
                entry.head = head.into();
            } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
                entry.branch = Some(branch.into());
            } else if line == "locked" {
                entry.locked = Some(None);
            } else if let Some(reason) = line.strip_prefix("locked ") {
                entry.locked = Some(Some(reason.into()));
            }
        }
        return Ok(Some(entry));
    }
    Ok(None)
}

/// Whether `a` and `b` name the same directory, even when it no longer exists
/// and the two reach it through different symlinked parents.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => with_real_parent(a) == with_real_parent(b),
    }
}

/// `path` with the symlinks to its folder followed, even when it no longer exists.
pub(crate) fn with_real_parent(path: &Path) -> PathBuf {
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// Markers in a worktree's git dir that git leaves while an operation is
/// stopped part way.
const IN_PROGRESS: [(&str, &str); 8] = [
    ("rebase-merge", "rebase"),
    // git am also uses rebase-apply, marking itself with this file.
    ("rebase-apply/applying", "am"),
    ("rebase-apply", "rebase"),
    ("MERGE_HEAD", "merge"),
    ("CHERRY_PICK_HEAD", "cherry-pick"),
    ("REVERT_HEAD", "revert"),
    // Outlives the *_HEAD files between steps of a multi-commit pick or revert.
    ("sequencer", "cherry-pick or revert"),
    ("BISECT_LOG", "bisect"),
];

fn operation_in_progress(repo: &Path, path: &Path) -> Result<Option<&'static str>> {
    let git_dir = PathBuf::from(git_at(repo, path, &["rev-parse", "--absolute-git-dir"])?.trim());
    Ok(IN_PROGRESS
        .iter()
        .find(|(marker, _)| git_dir.join(marker).exists())
        .map(|(_, op)| *op))
}

const HOLDS_SUBMODULE: &str = "a submodule, which loopherd won't look inside";

/// [`Borrowed::submodule`] for the linked worktree at `path`, where only a
/// populated gitlink counts: `worktree add` leaves a repo's real submodules
/// empty, and git, kept out of submodules, never enters an empty one.
fn submodule(repo: &Path, path: &Path) -> Result<Option<String>> {
    let index = git_at(repo, path, &["ls-files", "--stage", "-z"])?;
    let populated =
        gitlinks(&index).any(|sub| path.join(sub).join(".git").symlink_metadata().is_ok());
    let held = populated || git_dir(path)?.join("modules").exists();
    Ok(held.then(|| HOLDS_SUBMODULE.into()))
}

/// The paths of the gitlinks in `index`, an `ls-files --stage -z` listing.
fn gitlinks(index: &str) -> impl Iterator<Item = &str> {
    index
        .split('\0')
        .filter(|entry| entry.starts_with("160000 "))
        .filter_map(|entry| entry.split_once('\t').map(|(_, path)| path))
}

/// Ignored directories that are regenerated, so removing them loses nothing.
/// `.wrangler` holds Wrangler's temp files and local dev state.
const BUILD_DIRS: [&str; 3] = ["target", "node_modules", ".wrangler"];

/// Why the worktree at `path` isn't clean: changes, or an ignored file outside
/// [`BUILD_DIRS`], or a submodule, which git never enters.
fn unclean(repo: &Path, path: &Path) -> Result<Option<String>> {
    if let Some(sub) = submodule(repo, path)? {
        return Ok(Some(sub));
    }
    let status = git_at(
        repo,
        path,
        &[
            "status",
            "--porcelain",
            "-z",
            "--ignored=matching",
            "--ignore-submodules=all",
        ],
    )?;
    Ok(unclean_in(&status))
}

/// [`unclean`]'s reason from `git status --porcelain -z --ignored=matching`.
fn unclean_in(status: &str) -> Option<String> {
    // -z leaves paths unquoted. Rename entries carry a second path, but any
    // change returns before that matters.
    for entry in status.split('\0').filter(|e| !e.is_empty()) {
        let Some(ignored) = entry.strip_prefix("!! ") else {
            return Some("uncommitted or untracked changes".into());
        };
        if !in_build_dir(ignored) {
            return Some(format!(
                "ignored file {}",
                crate::private_names::quoted(ignored)
            ));
        }
    }
    None
}

/// `entry` is a path git reports, with a trailing `/` for a directory.
fn in_build_dir(entry: &str) -> bool {
    let (dirs, _file) = entry.rsplit_once('/').unwrap_or(("", entry));
    dirs.split('/').any(|dir| BUILD_DIRS.contains(&dir))
}

/// The shell command that removes `repo`'s linked worktree at `path`, along
/// with any files git would keep it for.
pub fn remove_linked_worktree_command(repo: &Path, path: &Path) -> String {
    let [repo, path] = [repo, path].map(|p| crate::shell::quote(&p.to_string_lossy()));
    format!("git -C {repo} worktree remove --force {path}")
}

/// `path` is one of `repo`'s worktrees other than its main checkout.
pub fn is_linked_worktree(repo: &Path, path: &Path) -> Result<bool> {
    let Ok(path) = path.canonicalize() else {
        return Ok(false);
    };
    let list = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(list
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .skip(1)
        .any(|linked| Path::new(linked).canonicalize().ok().as_ref() == Some(&path)))
}

/// The branch checked out at `path`, or `None` when HEAD is detached.
fn checked_out_branch(repo: &Path, path: &Path) -> Result<Option<String>> {
    let out = git_command(repo, path)?
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .context("run git")?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )),
        // --quiet reports "not a symbolic ref" as exit 1 and nothing else.
        Some(1) => Ok(None),
        _ => bail!(
            "git symbolic-ref HEAD: {}",
            crate::private_names::output(&out.stderr)
        ),
    }
}

fn is_ancestor(repo: &Path, commit: &str, of: &str) -> Result<bool> {
    let status = git_command(repo, repo)?
        .args(["merge-base", "--is-ancestor", commit, of])
        .status()
        .context("run git")?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git merge-base --is-ancestor {commit} {of} failed"),
    }
}

/// Returns a worktree at `slug`'s path detached at origin's default branch,
/// after a fetch. A worktree already there is moved to it, keeping untracked
/// files; one with tracked changes, commits not on it, or an untracked file in
/// the way of one it tracks is refused, untouched, as is any reuse while origin
/// can't be fetched. Creates no local branch.
pub fn ensure_detached_worktree(repo: &Path, slug: &str) -> Result<PathBuf> {
    let path = worktree_path(repo, slug);
    let reused = is_worktree(repo, &path)?;
    if reused {
        fetch(repo).with_context(|| {
            format!(
                "can't fetch origin to move {} to its default branch",
                path.display()
            )
        })?;
    } else {
        fetch(repo)?;
    }
    let base = default_branch(repo)?;
    if reused {
        if let Some(sub) = submodule(repo, &path)? {
            bail!(
                "{} holds {sub}; remove the worktree so it can start at {base}",
                path.display()
            );
        }
        let tracked_changes = git_at(
            repo,
            &path,
            &[
                "status",
                "--porcelain",
                "--untracked-files=no",
                "--ignore-submodules=all",
            ],
        )?;
        let head = git_at(repo, &path, &["rev-parse", "HEAD"])?;
        if !tracked_changes.is_empty() || !is_ancestor(repo, head.trim(), &base)? {
            bail!(
                "{} has commits or changes not on {base}; save or drop them, \
                 or remove the worktree, so it can start at {base}",
                path.display()
            );
        }
        let in_the_way = untracked_in_the_way(
            &path,
            &base,
            false,
            |args| git_at(repo, &path, args),
            |paths| sparse_cone(repo, &path, paths),
        )?;
        if let Some(in_the_way) = in_the_way {
            bail!(
                "{} {}; save or remove it, or remove the worktree, so it can start at {base}",
                path.display(),
                in_the_way.describe(&base)
            );
        }
        git_at(repo, &path, &["checkout", "--quiet", "--detach", &base])?;
        return Ok(path);
    }
    let path_str = path.to_str().context("worktree path is not UTF-8")?;
    git(
        repo,
        &["worktree", "add", "--quiet", "--detach", path_str, &base],
    )?;
    Ok(path)
}

/// Returns a clone at `slug`'s path detached at origin's default branch,
/// after a fetch. A clone already there is moved to that branch's head under
/// [`ensure_detached_worktree`]'s rules for a reused worktree, refused
/// untouched where those refuse, keeping its untracked files; git reads it
/// only through a [`Borrowed`] git dir, never with the clone's own config. A
/// linked worktree already at that path is reused as
/// [`ensure_detached_worktree`] reuses it.
pub fn ensure_detached_clone(repo: &Path, slug: &str) -> Result<PathBuf> {
    refuse_marked_clone(repo)?;
    let path = worktree_path(repo, slug);
    // Before the worktree list, which still names a deleted worktree's path.
    let reused = is_clone(repo, &path)?;
    if !reused && is_worktree(repo, &path)? {
        return ensure_detached_worktree(repo, slug);
    }
    if reused {
        fetch(repo).with_context(|| {
            format!(
                "can't fetch origin to move {} to its default branch",
                path.display()
            )
        })?;
    } else {
        fetch(repo)?;
    }
    let base = default_branch(repo)?;
    let sha = git(
        repo,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let sha = sha.trim();
    if !reused {
        make_clone(repo, &path, &[vec!["checkout", "--quiet", "--detach", sha]])?;
        return Ok(path);
    }
    let clone = Borrowed::new(repo, &path)?;
    let refuse = |why: String| {
        bail!(
            "{} {why}; remove the clone so a new one can start at {base}",
            path.display()
        )
    };
    if let Some(op) = clone.operation() {
        return refuse(format!("has a {op} in progress"));
    }
    if let Some(sub) = clone.submodule()? {
        return refuse(format!("holds {sub}"));
    }
    let tracked_changes = clone.git(&[
        "status",
        "--porcelain",
        "--untracked-files=no",
        "--ignore-submodules=all",
    ])?;
    move_detached_clone(repo, &clone, tracked_changes.is_empty(), &base, sha)?;
    Ok(path)
}

/// Detaches `clone` at `sha`, `base`'s head, unless it has tracked changes,
/// a HEAD neither the main checkout nor origin holds, or an untracked file
/// where `sha` tracks one.
fn move_detached_clone(
    repo: &Path,
    clone: &Borrowed,
    clean: bool,
    base: &str,
    sha: &str,
) -> Result<()> {
    let path = clone.clone.display();
    let held = clone.head == sha
        || (has_commit(repo, &clone.head) && is_ancestor(repo, &clone.head, sha)?)
        // A PR reviewer's clone, left at the PR's head.
        || clone
            .unheld(repo, vec![("HEAD".into(), clone.head.clone())], &[], None, &mut None)?
            .is_empty();
    if !clean {
        bail!(
            "{path} has commits or changes not on {base}; save or drop them, \
             or remove the clone, so it can start at {base}"
        );
    }
    if !held {
        bail!(
            "{path}'s HEAD is on no origin branch and not on {base}; push or drop \
             its commits, or remove the clone, so it can start at {base}"
        );
    }
    if clone.head == sha && clone.branch.is_none() {
        return Ok(());
    }
    // A clone's sparse-checkout config is its member's, so every path counts.
    // Retire keeps a clone for the human's files, ignored ones included.
    let in_the_way = untracked_in_the_way(
        &clone.clone,
        sha,
        true,
        |args| clone.git(args),
        |_| Ok(None),
    )?;
    if let Some(in_the_way) = in_the_way {
        bail!(
            "{path} {}; save or remove it, or remove the clone, so it can start at {base}",
            in_the_way.describe(base)
        );
    }
    let refspec = format!("+refs/remotes/{base}:refs/remotes/{base}");
    clone.update(repo, &refspec, &["checkout", "--quiet", "--detach", sha])
}

/// A file or directory in a worktree that checking out a rev would overwrite.
struct InTheWay {
    file: String,
    /// The path the rev tracks there: the file itself, a file where its
    /// directory is, or a file inside it.
    tracked: String,
    ignored: bool,
}

impl InTheWay {
    fn describe(&self, base: &str) -> String {
        let kind = if self.ignored { "ignored" } else { "untracked" };
        format!(
            "has {kind} file {} where {base} tracks {}",
            crate::private_names::quoted(&self.file),
            self.tracked
        )
    }
}

/// The first untracked file in the worktree at `path` that checking out
/// `rev` would overwrite. Ignored files count only `with_ignored`. `git` runs
/// git there, and `cone` gives the paths its sparse checkout writes.
fn untracked_in_the_way(
    path: &Path,
    rev: &str,
    with_ignored: bool,
    git: impl Fn(&[&str]) -> Result<String>,
    cone: impl FnOnce(&mut dyn Iterator<Item = &str>) -> Result<Option<BTreeSet<String>>>,
) -> Result<Option<InTheWay>> {
    let untracked = git(&["ls-files", "-z", "--others", "--exclude-standard"])?;
    // A wholly ignored directory, such as target/, is listed once.
    let ignored = match with_ignored {
        true => git(&[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ])?,
        false => String::new(),
    };
    let tree = git(&["ls-tree", "-r", "-z", rev])?;
    let tracked: BTreeMap<&str, bool> = tree
        .split('\0')
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(meta, path)| (path, meta.starts_with("160000 ")))
        .collect();
    let cone = cone(&mut tracked.keys().copied())?;
    let first_inside = |dir: &str, cone: Option<&BTreeSet<String>>| {
        tracked
            .range(dir..)
            .map(|(path, _)| *path)
            .take_while(|path| path.starts_with(dir))
            .find(|path| cone.is_none_or(|cone| cone.contains(*path)))
            .map(str::to_string)
    };
    let in_the_way = |listed: &str, ignored: bool| {
        // An untracked nested repository is listed as its directory.
        let file = listed.trim_end_matches('/');
        let is_dir = file.len() < listed.len();
        // A submodule's path holds its own checkout, so git keeps files inside it.
        let itself_or_a_parent = Path::new(file)
            .ancestors()
            .filter_map(Path::to_str)
            .find(|p| match tracked.get(p) {
                Some(&gitlink) => !gitlink || (*p == file && !is_dir),
                None => false,
            });
        // git doesn't write a path outside the sparse cone, but anything at
        // it, even through a nested repo or a symlinked directory, would still
        // show as a tracked change; only a regular file holds nothing there.
        let regular_file =
            !is_dir && std::fs::symlink_metadata(path.join(file)).is_ok_and(|meta| meta.is_file());
        let cone = cone.as_ref().filter(|_| regular_file);
        let tracked = itself_or_a_parent
            .map(str::to_string)
            .or_else(|| first_inside(&format!("{file}/"), cone))?;
        Some(InTheWay {
            file: file.to_string(),
            tracked,
            ignored,
        })
    };
    let entries = |out: &str| -> Vec<String> {
        out.split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
    };
    if let Some(found) = entries(&untracked)
        .iter()
        .find_map(|f| in_the_way(f, false))
    {
        return Ok(Some(found));
    }
    // Everything in a listed directory is ignored, and git won't list it
    // level by level, so walk it only where rev writes into it.
    let mut pending = entries(&ignored);
    while let Some(entry) = pending.pop() {
        let dir = path.join(&entry);
        let nested_repo = dir.join(".git").exists();
        if entry.ends_with('/') && !nested_repo && first_inside(&entry, None).is_some() {
            let mut children = std::fs::read_dir(&dir)
                .with_context(|| format!("read {}", dir.display()))?
                .map(|child| {
                    let child = child?;
                    let slash = if child.file_type()?.is_dir() { "/" } else { "" };
                    Ok(format!(
                        "{entry}{}{slash}",
                        child.file_name().to_string_lossy()
                    ))
                })
                .collect::<std::io::Result<Vec<_>>>()?;
            children.sort_unstable_by(|a, b| b.cmp(a));
            pending.extend(children);
            continue;
        }
        // git replaces a directory that holds no file.
        if let Some(found) = in_the_way(&entry, true).filter(|_| holds_a_file(&dir)) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Whether `path` is a file or symlink, or a directory with one somewhere
/// inside. An unreadable directory counts as holding one.
fn holds_a_file(path: &Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        return true;
    }
    std::fs::read_dir(path).map_or(true, |children| {
        children.flatten().any(|child| holds_a_file(&child.path()))
    })
}

/// Those of `paths` the sparse checkout at `path` writes, or `None` when it
/// isn't sparse or git can't say, so every path counts.
fn sparse_cone<'a>(
    repo: &Path,
    path: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> Result<Option<BTreeSet<String>>> {
    let sparse = git_command(repo, path)?
        .args(["config", "--bool", "core.sparseCheckout"])
        .output()
        .context("run git")?;
    if String::from_utf8_lossy(&sparse.stdout).trim() != "true" {
        return Ok(None);
    }
    let input = paths.flat_map(|p| p.bytes().chain([0])).collect();
    let out = git_fed(repo, path, &["sparse-checkout", "check-rules", "-z"], input)?;
    // git before 2.41 has no check-rules, and it fails without a patterns file.
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
    ))
}

/// Turns hooks off: a member writes its clone's, and a lead or an unsandboxed
/// member may write those of the shared `.git`. D248 lists the git that runs
/// without this.
const NO_HOOKS: [&str; 2] = ["-c", HOOKS_PATH_OFF];

#[cfg(unix)]
const HOOKS_PATH_OFF: &str = "core.hooksPath=/dev/null";

/// The null device, which git-lfs can't install its hooks into (D248). A bare
/// `NUL` is relative: git runs `NUL\<hook>.exe` from a real folder of that name.
#[cfg(windows)]
const HOOKS_PATH_OFF: &str = r"core.hooksPath=\\.\NUL";

/// Keeps git out of a member's submodules, whose config the member writes. A
/// status still needs `--ignore-submodules=all`: `.gitmodules` can override
/// `diff.ignoreSubmodules`.
const NO_SUBMODULES: [&str; 6] = [
    "-c",
    "submodule.recurse=false",
    "-c",
    "fetch.recurseSubmodules=false",
    "-c",
    "diff.ignoreSubmodules=all",
];

/// `rev` as a full commit sha when, after a fetch, it is on one of the
/// branches origin lists; `None` when it names no commit there. Prunes no
/// ref, so a branch gone from origin keeps its tracking ref.
pub fn pushed_commit(repo: &Path, rev: &str) -> Result<Option<String>> {
    fetch(repo)?;
    let Ok(sha) = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    ) else {
        return Ok(None);
    };
    let sha = sha.trim();
    for (tip, _) in origin_heads(repo)? {
        if has_commit(repo, &tip) && is_ancestor(repo, sha, &tip)? {
            return Ok(Some(sha.to_string()));
        }
    }
    Ok(None)
}

/// Origin's branches that contain `sha` as of the last fetch, as each tip's
/// sha and its name.
pub fn origin_branches_containing(repo: &Path, sha: &str) -> Result<Vec<(String, String)>> {
    let refs = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname:strip=3)",
            "--contains",
            sha,
            "refs/remotes/origin",
        ],
    )?;
    Ok(refs
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, name)| *name != "HEAD")
        .map(|(tip, name)| (tip.to_string(), name.to_string()))
        .collect())
}

/// Each branch and tag origin lists, as its sha and its name: a branch's
/// bare, a tag's as `refs/tags/<tag>`.
fn origin_refs(repo: &Path) -> Result<Vec<(String, String)>> {
    let refs = remote_git(repo, &["ls-remote", "--heads", "--tags", "origin"])?;
    Ok(refs
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(_, name)| !name.ends_with("^{}"))
        .map(|(sha, name)| {
            let name = name.strip_prefix("refs/heads/").unwrap_or(name);
            (sha.to_string(), name.to_string())
        })
        .collect())
}

/// Each branch origin lists, as its tip's sha and its name.
fn origin_heads(repo: &Path) -> Result<Vec<(String, String)>> {
    let heads = remote_git(repo, &["ls-remote", "--heads", "origin"])?;
    Ok(heads
        .lines()
        .filter_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            Some((
                sha.to_string(),
                name.strip_prefix("refs/heads/")?.to_string(),
            ))
        })
        .collect())
}

fn has_commit(repo: &Path, sha: &str) -> bool {
    git(repo, &["cat-file", "-e", &format!("{sha}^{{commit}}")]).is_ok()
}

/// A commit merged with an origin branch in a detached clone.
pub struct Merged {
    pub path: PathBuf,
    /// The branch merged in, as `origin/<branch>`: the one asked for, else origin's default.
    pub base: String,
    pub base_sha: String,
    /// The files a conflicting merge left unmerged; the clone is then at `sha`.
    pub conflicts: Vec<String>,
    /// Warnings naming what an older gate left that was moved aside but wouldn't delete.
    pub left: Vec<String>,
}

/// Checks out `sha` in the detached clone at `slug`'s path and merges into
/// it origin's `base` branch, which origin must list, else its default
/// branch, with no hooks. The clone is reused, its ignored files kept as a
/// build cache, and holds nothing else; one with a branch is refused. An error
/// also names what was moved aside but wouldn't delete.
pub fn merge_with_base(repo: &Path, slug: &str, sha: &str, base: Option<&str>) -> Result<Merged> {
    let mut left = vec![];
    let merged = merge_in_gate_clone(repo, slug, sha, base, &mut left);
    let merged = naming_left(merged, &left)?;
    Ok(Merged { left, ..merged })
}

/// [`merge_with_base`]'s work, naming what's left in `left` alone.
fn merge_in_gate_clone(
    repo: &Path,
    slug: &str,
    sha: &str,
    base: Option<&str>,
    left: &mut Vec<String>,
) -> Result<Merged> {
    let path = worktree_path(repo, slug);
    let (base, base_sha) = match base {
        Some(branch) => {
            let tip = origin_heads(repo)?
                .into_iter()
                .find(|(_, name)| name == branch)
                .map(|(tip, _)| tip);
            let Some(tip) = tip else {
                bail!("refused: origin has no branch {branch}");
            };
            if !has_commit(repo, &tip) {
                bail!(
                    "refused: origin's {branch} is at {tip}, which isn't fetched here: \
                     gate again if it moved since the fetch, else fetch it into this clone"
                );
            }
            (format!("origin/{branch}"), tip)
        }
        None => {
            let base = default_branch(repo)?;
            let tip = git(
                repo,
                &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
            )?;
            let tip = tip.trim().to_string();
            (base, tip)
        }
    };
    ensure_gate_clone(repo, &path, left)?;
    // Gates run one at a time per lead, so a lock left here is a dead broker's.
    let _ = std::fs::remove_file(path.join(".git/index.lock"));
    let in_gate = |args: &[&str]| clone_git(&path, HOOKS_PATH_OFF, args);
    let main = repo.to_str().context("repo path is not UTF-8")?;
    // The main checkout's carried protocol.*.allow is for origin; this
    // fetch reads the main checkout itself, by path.
    in_gate(&[
        "-c",
        "protocol.file.allow=always",
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        main,
        sha,
        &base_sha,
    ])?;
    in_gate(&["reset", "--quiet", "--hard"])?;
    // Cleaned again after the checkout and the merge: a file the old
    // checkout ignored is untracked, not ignored, once the new one doesn't.
    let clean = || in_gate(&["clean", "--quiet", "-ffd"]);
    clean()?;
    in_gate(&["checkout", "--quiet", "--force", "--detach", sha])?;
    clean()?;
    let merge = [
        "-c",
        "user.name=loopherd",
        "-c",
        "user.email=loopherd@localhost",
        "-c",
        "merge.ff=true",
        "merge",
        "--quiet",
        "--no-edit",
        "--no-gpg-sign",
        "--no-verify-signatures",
        &base_sha,
    ];
    let merged = in_gate(&merge);
    let unmerged = in_gate(&["diff", "--name-only", "--diff-filter=U"])?;
    let conflicts: Vec<String> = unmerged.lines().map(str::to_string).collect();
    match merged {
        Ok(_) => {}
        Err(_) if !conflicts.is_empty() => {
            in_gate(&["merge", "--abort"])?;
        }
        Err(e) => return Err(e),
    }
    clean()?;
    Ok(Merged {
        path,
        base,
        base_sha,
        conflicts,
        left: vec![],
    })
}

/// Makes a gate's detached clone at `path`, or keeps the one there. A linked
/// worktree an older gate left there, or one deleted by hand, is removed
/// first, and anything else there set aside; a clone or worktree with a branch
/// checked out, or a clone of another origin, is refused untouched.
/// The clone is made beside `path` and moved there once whole, so a gate
/// killed while cloning leaves only what the next one deletes, by its marker;
/// anything unmarked there is refused untouched. A clone made for a checkout
/// that's gone, as after `repo` moves, is made again. Copies earlier gates
/// left are deleted; `left` gets a warning for each that won't go, or that this
/// gate leaves, also when it fails.
fn ensure_gate_clone(repo: &Path, path: &Path, left: &mut Vec<String>) -> Result<()> {
    let refuse = |branch: String| {
        bail!(
            "refused: {} has branch {branch} checked out, so it isn't a gate's",
            path.display()
        )
    };
    let making = gate_clone_in_making(path)?;
    let sweep = |making: &Path| [path, making].map(aside::sweep).concat();
    if is_clone(repo, path)? {
        return match clone_branch(path)? {
            Some(branch) => refuse(branch),
            None => {
                left.extend(sweep(&making));
                Ok(())
            }
        };
    }
    let orphaned = orphaned_clone_origin(repo, path)?;
    let other = match &orphaned {
        Some(theirs) => why_other_origin(repo, theirs)?,
        None => other_origin(repo, path)?,
    };
    if let Some(why) = other {
        bail!("refused: {} is {why}", path.display());
    }
    if orphaned.is_some()
        && let Some(branch) = clone_branch(path)?
    {
        return refuse(branch);
    }
    let half_made = making.symlink_metadata().is_ok();
    if half_made
        && marked_clone_origin(repo, &making)?.is_none()
        && orphaned_clone_origin(repo, &making)?.is_none()
    {
        bail!(
            "refused: {} isn't a clone loopherd made for {}; \
             once nothing in it is needed, delete it by hand",
            making.display(),
            repo.display()
        );
    }
    git(repo, &["worktree", "prune"])?;
    let linked = is_worktree(repo, path)?;
    if linked {
        if let Some(branch) = checked_out_branch(repo, path)? {
            return refuse(branch);
        }
    } else if orphaned.is_none() && path.join(".git").symlink_metadata().is_ok() {
        bail!(
            "refused: {} is a checkout loopherd didn't make; once its work is pushed, \
             delete it by hand",
            path.display()
        );
    }
    left.extend(sweep(&making));
    if linked {
        left.extend(remove_worktree(repo, path)?);
    }
    if path.symlink_metadata().is_ok() {
        left.extend(set_aside(path)?);
    }
    if half_made {
        left.extend(set_aside(&making)?);
    }
    make_clone(repo, &making, &[vec!["checkout", "--quiet", "--detach"]])?;
    std::fs::rename(&making, path)
        .with_context(|| format!("move {} to {}", making.display(), path.display()))
}

/// Where [`ensure_gate_clone`] makes the clone it then moves to `path`.
fn gate_clone_in_making(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().context("a gate's path has a name")?;
    let mut making = std::ffi::OsString::from(".");
    making.push(name);
    making.push(".making");
    Ok(path.with_file_name(making))
}

/// Removes the clone or linked worktree at `path`, with whatever it holds.
/// The warning names a clone's moved-aside copy that wouldn't delete.
pub fn remove_worktree(repo: &Path, path: &Path) -> Result<Option<String>> {
    if is_clone(repo, path)? {
        return remove_clone(path);
    }
    let path_str = path.to_str().context("worktree path is not UTF-8")?;
    git(repo, &["worktree", "remove", "--force", path_str])?;
    Ok(None)
}

/// Removes the worktree at `path`, then local `branch`, which it had checked
/// out; a clone holds its own branches, so goes with them. The warning names
/// a clone's moved-aside copy that wouldn't delete.
pub fn remove_worktree_and_branch(
    repo: &Path,
    path: &Path,
    branch: &str,
) -> Result<Option<String>> {
    if is_clone(repo, path)? {
        return remove_clone(path);
    }
    let head = git(
        repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )?;
    remove_worktree(repo, path)?;
    delete_branch(repo, branch, head.trim())?;
    Ok(None)
}

pub fn has_local_branch(repo: &Path, branch: &str) -> bool {
    has_ref(repo, &format!("refs/heads/{branch}"))
}

fn is_worktree(repo: &Path, path: &Path) -> Result<bool> {
    let Ok(wanted) = path.canonicalize() else {
        return Ok(false);
    };
    let list = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(list
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .any(|p| Path::new(p).canonicalize().is_ok_and(|p| p == wanted)))
}

/// The tree checked out on `branch`: the main checkout or a linked worktree
/// git lists, else a clone at `branch`'s [`worktree_path`].
fn find_worktree(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let list = git(repo, &["worktree", "list", "--porcelain"])?;
    let wanted = format!("branch refs/heads/{branch}");
    let mut current = None;
    for line in list.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if line == wanted {
            return Ok(current);
        }
    }
    let path = worktree_path(repo, branch);
    if is_clone(repo, &path)? && clone_branch(&path)?.as_deref() == Some(branch) {
        return Ok(Some(path));
    }
    Ok(None)
}

/// The paths a member's commits change that origin's default branch lacks:
/// on `branch` here or on origin, and at the head of its `checkout`, a
/// clone or linked worktree. A path whose copy matches the default
/// branch's, as after a squash merge, isn't counted.
pub fn unmerged_paths(
    repo: &Path,
    checkout: Option<&Path>,
    branch: Option<&str>,
) -> Result<BTreeSet<String>> {
    fetch(repo)?;
    let base = default_branch(repo)?;
    let mut tips: Vec<(String, Vec<PathBuf>)> = vec![];
    let branches = branch.filter(|b| !b.is_empty()).into_iter();
    for tip in branches.flat_map(|b| {
        [
            format!("refs/heads/{b}"),
            format!("refs/remotes/origin/{b}"),
        ]
    }) {
        if git(repo, &["rev-parse", "--verify", "--quiet", &tip]).is_ok() {
            tips.push((tip, vec![]));
        }
    }
    if let Some(dir) = checkout.filter(|dir| dir.is_dir()) {
        let head = git_at(repo, dir, &["rev-parse", "HEAD"])?
            .trim()
            .to_string();
        let objects = match is_clone(repo, dir)? {
            true => vec![std::path::absolute(dir.join(".git/objects"))?],
            false => vec![],
        };
        tips.push((head, objects));
    }
    let mut paths = BTreeSet::new();
    for (tip, objects) in tips {
        let names = |range: &[&str]| -> Result<BTreeSet<String>> {
            let args = [&["diff", "--no-renames", "--name-only", "-z"][..], range].concat();
            let out = git_seeing(repo, &objects, &args)?;
            Ok(out
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect())
        };
        let changed = names(&[&format!("{base}...{tip}")])?;
        let differs = names(&[&base, &tip])?;
        paths.extend(changed.intersection(&differs).cloned());
    }
    Ok(paths)
}

/// Origin's default branch as `origin/<branch>`, warning once per run when it
/// falls back or the local origin/HEAD is stale.
pub fn default_branch(repo: &Path) -> Result<String> {
    let (branch, warning) = default_branch_and_warning(repo)?;
    if let Some(warning) = warning {
        warn_once(warning);
    }
    Ok(branch)
}

/// Prints `warning` to stderr unless this run already has.
fn warn_once(warning: String) {
    static SHOWN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    if !shown.contains(&warning) {
        eprintln!("{warning}");
        shown.insert(warning);
    }
}

/// Origin's default branch as the remote reports it, falling back to the local
/// origin/HEAD, which git never updates after the clone.
fn default_branch_and_warning(repo: &Path) -> Result<(String, Option<String>)> {
    let remote = match remote_head(repo)? {
        RemoteHead::Branch(remote) => remote,
        RemoteHead::NoBranch => {
            let local = local_default_branch(repo)?;
            let warning = format!(
                "warning: origin's HEAD names no branch (detached or unborn); \
                 using the local origin/HEAD, {local}"
            );
            return Ok((local, Some(warning)));
        }
        RemoteHead::Unreachable { error, hint } => {
            let local = local_default_branch(repo)?;
            let mut warning = format!(
                "warning: couldn't ask origin for its default branch ({error}); \
                 using the local origin/HEAD, {local}"
            );
            if let Some(hint) = hint {
                warning = format!("{warning}\n{hint}");
            }
            return Ok((local, Some(warning)));
        }
    };
    require_fetched(repo, &remote)?;
    let local = git(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    );
    let warning = local
        .ok()
        .map(|local| local.trim().to_string())
        .filter(|local| *local != remote)
        .map(|local| {
            format!(
                "warning: origin's default branch is {remote}, but the local \
                 origin/HEAD points at {local}; fix it with \
                 `git -C {} remote set-head origin --auto`",
                repo.display()
            )
        });
    Ok((remote, warning))
}

/// Errors unless the clone's fetch refspec brought `remote` down.
fn require_fetched(repo: &Path, remote: &str) -> Result<()> {
    if has_ref(repo, &format!("refs/remotes/{remote}")) {
        return Ok(());
    }
    let branch = remote.strip_prefix("origin/").unwrap_or(remote);
    let refspecs = git(repo, &["config", "--get-all", "remote.origin.fetch"]).unwrap_or_default();
    let refspecs = refspecs.lines().map(crate::private_names::quoted);
    let refspecs = refspecs.collect::<Vec<_>>().join(", ");
    bail!(
        "origin's default branch is {branch}, but this clone's fetch refspec \
         ({refspecs}) doesn't fetch it; add it with \
         `git -C {} remote set-branches --add origin {branch}`",
        repo.display()
    )
}

enum RemoteHead {
    Branch(String),
    /// Detached or unborn.
    NoBranch,
    Unreachable {
        /// The first line of why ls-remote failed.
        error: String,
        hint: Option<&'static str>,
    },
}

fn remote_head(repo: &Path) -> Result<RemoteHead> {
    match remote_git(repo, &["ls-remote", "--symref", "origin", "HEAD"]) {
        Ok(out) => Ok(parse_head_symref(&out).map_or(RemoteHead::NoBranch, RemoteHead::Branch)),
        Err(e) if e.is::<TimedOut>() => Err(e),
        Err(e) => Ok(RemoteHead::Unreachable {
            error: e.to_string().lines().next().unwrap_or_default().to_string(),
            hint: e.downcast_ref::<RemoteFailed>().and_then(|f| f.hint),
        }),
    }
}

/// The `origin/<branch>` that `ls-remote --symref` output names as HEAD.
fn parse_head_symref(out: &str) -> Option<String> {
    out.lines()
        .filter_map(|l| l.strip_prefix("ref: refs/heads/")?.split_once('\t'))
        .find(|(_, name)| *name == "HEAD")
        .map(|(branch, _)| format!("origin/{branch}"))
}

fn local_default_branch(repo: &Path) -> Result<String> {
    let head = git(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .or_else(|_| {
        remote_git(repo, &["remote", "set-head", "origin", "--auto"])?;
        git(
            repo,
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        )
    })
    .context("find origin's default branch")?;
    Ok(head.trim().to_string())
}

fn has_ref(repo: &Path, name: &str) -> bool {
    git(repo, &["show-ref", "--verify", "--quiet", name]).is_ok()
}

/// Overrides [`REMOTE_TIMEOUT`], in seconds.
pub(crate) const TIMEOUT_VAR: &str = "LOOPHERD_GIT_TIMEOUT";

/// How long a call to origin may take before loopherd gives up on it.
pub const REMOTE_TIMEOUT: Duration = Duration::from_secs(120);

/// The most catching a kept branch up waits on each call to origin, so an
/// unreachable origin delays a spawn by this, not [`REMOTE_TIMEOUT`].
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(10);

/// The most [`TIMEOUT_VAR`] may ask for. It keeps the deadline well inside
/// what `Instant` can hold, so computing it can't overflow.
const MAX_REMOTE_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Fetches origin, retrying once on a lost ref-lock race.
fn fetch(repo: &Path) -> Result<()> {
    remote_git_retrying_lost_race(repo, &["fetch", "--quiet", "origin"], remote_timeout()?)?;
    Ok(())
}

/// A fetch by [`remote_git_within`], retried once if another fetch in the
/// repo won the race to update a ref; the retry finds that ref current.
fn remote_git_retrying_lost_race(repo: &Path, args: &[&str], within: Duration) -> Result<String> {
    match remote_git_within(repo, args, within) {
        Err(e) if lost_ref_lock_race(&e) => remote_git_within(repo, args, within),
        result => result,
    }
}

fn lost_ref_lock_race(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RemoteFailed>()
        .is_some_and(|failed| failed.printed("cannot lock ref"))
}

fn remote_git(repo: &Path, args: &[&str]) -> Result<String> {
    remote_git_within(repo, args, remote_timeout()?)
}

/// How long loopherd lets git, a queue's source or a done check run.
pub fn remote_timeout() -> Result<Duration> {
    let Some(secs) = std::env::var_os(TIMEOUT_VAR) else {
        return Ok(REMOTE_TIMEOUT);
    };
    let secs = secs.to_string_lossy();
    match secs.parse().map(Duration::from_secs) {
        Ok(t) if !t.is_zero() && t <= MAX_REMOTE_TIMEOUT => Ok(t),
        _ => bail!(
            "{TIMEOUT_VAR} must be a whole number of seconds from 1 to {}, not '{secs}'",
            MAX_REMOTE_TIMEOUT.as_secs()
        ),
    }
}

/// A remote call that didn't finish in time.
#[derive(Debug)]
struct TimedOut(String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimedOut {}

/// Runs git against origin with no credential prompt, killing it and its
/// helpers after `timeout`.
fn remote_git_within(repo: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut command = git_command(repo, repo)?;
    command.args(args);
    run_remote(repo, command, args, timeout)
}

/// Runs `command`, git with `args` reaching origin as `repo` would, under
/// [`remote_git_within`]'s rules.
fn run_remote(
    repo: &Path,
    mut command: Command,
    args: &[&str],
    timeout: Duration,
) -> Result<String> {
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        // Untranslated, so the messages matched on below read the same everywhere.
        .env("LC_ALL", "C");
    let batch_mode = !has_own_ssh_setting(repo);
    if batch_mode {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let Some(out) = run_within(&mut command, timeout).context("run git")? else {
        return Err(TimedOut(format!(
            "git {}: origin didn't answer within {}; \
             check your credentials, ssh agent and network, or raise the \
             limit with {TIMEOUT_VAR}=<seconds>",
            crate::private_names::command(args, 1),
            humantime::format_duration(timeout)
        ))
        .into());
    };
    if !out.status.success() {
        let printed = |bytes| String::from_utf8_lossy(bytes).trim().to_string();
        let stderr = printed(&out.stderr);
        let hint = (batch_mode && ssh_refused(&stderr)).then_some(SSH_PROMPT_HINT);
        return Err(RemoteFailed {
            command: crate::private_names::command(args, 1),
            stderr,
            stdout: printed(&out.stdout),
            hint,
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The most lines of a failed git call's output an error keeps, so a hook
/// that runs a test suite doesn't flood it.
const KEPT_LINES: usize = 20;

fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let cut = lines.len().saturating_sub(KEPT_LINES);
    let kept = lines[cut..].join("\n");
    match cut {
        0 => kept,
        n => format!("[{n} earlier lines cut]\n{kept}"),
    }
}

const SSH_PROMPT_HINT: &str = "hint: if ssh needed a passphrase or host-key prompt, set \
                               SSH_ASKPASS_REQUIRE=prefer (with SSH_ASKPASS and a display) \
                               to allow a GUI one";

/// Whether git's stderr looks like an ssh auth or host-key failure, which a
/// blocked prompt can cause.
fn ssh_refused(stderr: &str) -> bool {
    [
        "Permission denied",
        "Host key verification failed",
        "passphrase",
    ]
    .iter()
    .any(|sign| stderr.contains(sign))
}

/// A remote call that ran and failed.
#[derive(Debug)]
struct RemoteFailed {
    /// git's arguments.
    command: String,
    /// What git and its hooks printed, uncut: callers match on it.
    stderr: String,
    /// A pre-push hook's stdout lands here.
    stdout: String,
    hint: Option<&'static str>,
}

impl RemoteFailed {
    fn printed(&self, text: &str) -> bool {
        self.stderr.contains(text) || self.stdout.contains(text)
    }
}

impl std::fmt::Display for RemoteFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let last = |printed| last_lines(&crate::private_names::quoted(printed));
        write!(f, "git {}: {}", self.command, last(&self.stderr))?;
        if !self.stdout.is_empty() {
            write!(f, "\nstdout: {}", last(&self.stdout))?;
        }
        if let Some(hint) = self.hint {
            write!(f, "\n{hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RemoteFailed {}

/// Whether the user chose how git runs ssh or how ssh prompts, which BatchMode
/// must not override.
fn has_own_ssh_setting(repo: &Path) -> bool {
    ["GIT_SSH_COMMAND", "GIT_SSH"]
        .iter()
        .any(|var| std::env::var_os(var).is_some())
        || askpass_will_prompt()
        || !core_ssh_command_unset(repo)
}

/// Whether ssh will ask through an askpass program rather than the terminal.
/// ssh matches `SSH_ASKPASS_REQUIRE` case-insensitively but untrimmed.
fn askpass_will_prompt() -> bool {
    let Some(require) = std::env::var_os("SSH_ASKPASS_REQUIRE") else {
        return false;
    };
    let require = require.to_string_lossy();
    if require.eq_ignore_ascii_case("force") {
        return true;
    }
    // Without a display, prefer falls back to the terminal.
    require.eq_ignore_ascii_case("prefer")
        && non_empty_var("SSH_ASKPASS")
        && (non_empty_var("DISPLAY") || non_empty_var("WAYLAND_DISPLAY"))
}

fn non_empty_var(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// Only a clean "not set" counts: a config git can't read may hold one.
fn core_ssh_command_unset(repo: &Path) -> bool {
    let Ok(mut command) = git_command(repo, repo) else {
        return false;
    };
    let status = command
        .args(["config", "--get", "core.sshCommand"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(s) if s.code() == Some(1))
}

/// The git dir of the checkout at `checkout`, read from its `.git` without
/// asking git, which would follow a `commondir` file anyone who can write the
/// shared `.git` (a sandboxed lead) can plant. A `.git` file must be a plain
/// one: a member can make its clone's a FIFO, which a read would block on.
pub(crate) fn git_dir(checkout: &Path) -> Result<PathBuf> {
    let dot_git = checkout.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    let not_a_checkout = || format!("{} is not a git checkout", checkout.display());
    let mut text = String::new();
    let file = crate::report::plain_file_to_read(&dot_git).with_context(not_a_checkout)?;
    std::io::Read::read_to_string(&mut std::io::Read::take(file, 1 << 16), &mut text)
        .with_context(not_a_checkout)?;
    Ok(checkout.join(
        text.strip_prefix("gitdir:")
            .with_context(|| format!("{} has no gitdir line", dot_git.display()))?
            .trim(),
    ))
}

/// The common git dir of the checkout at `repo`; see [`git_dir`].
pub fn common_dir(repo: &Path) -> Result<PathBuf> {
    let git_dir = git_dir(repo)?;
    Ok(match git_dir.parent() {
        Some(worktrees) if worktrees.file_name() == Some("worktrees".as_ref()) => worktrees
            .parent()
            .context("worktrees dir at the filesystem root")?
            .to_path_buf(),
        _ => git_dir,
    })
}

/// What git reads from a `config.worktree` when sparse checkout wrote it.
const SPARSE_KEYS: [&str; 3] = [
    "core.sparsecheckout",
    "core.sparsecheckoutcone",
    "index.sparse",
];

/// git pinned to one repo's common git dir, its `config.worktree` files
/// checked once (see [`PinnedGit::new`]), for running in many checkouts.
pub(crate) struct PinnedGit {
    common: PathBuf,
    /// Whether git reads `config.worktree` files at all.
    worktree_config: bool,
    /// The git dirs whose `config.worktree` [`PinnedGit::new`] checked,
    /// canonical so any spelling of one matches.
    checked: Vec<PathBuf>,
}

impl PinnedGit {
    /// Fails when git run in a checkout of `repo`, or a git it starts in
    /// another worktree (as `worktree remove` does), could read a
    /// `config.worktree` setting anything but sparse checkout: a sandboxed
    /// lead can write those files.
    pub(crate) fn new(repo: &Path) -> Result<Self> {
        let repo =
            std::path::absolute(repo).with_context(|| format!("repo: {}", repo.display()))?;
        let repo = plain_path(&repo);
        let common = common_dir(&repo)?;
        let on = config_values(
            &common.join("config"),
            &["--bool", "--get", "extensions.worktreeConfig"],
        )?;
        let worktree_config = on.trim() == "true";
        let mut git_dirs = vec![];
        if worktree_config {
            git_dirs.push(common.clone());
            let worktrees = common.join("worktrees");
            match std::fs::read_dir(&worktrees) {
                Ok(admin) => {
                    for entry in admin {
                        let entry =
                            entry.with_context(|| format!("read {}", worktrees.display()))?;
                        git_dirs.push(entry.path());
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("read {}", worktrees.display()));
                }
            }
            for dir in &git_dirs {
                refuse_config_worktree(
                    dir,
                    &format!("loopherd won't run git in {}'s checkouts", repo.display()),
                )?;
            }
        }
        Ok(Self {
            common,
            worktree_config,
            checked: git_dirs
                .iter()
                .filter_map(|d| d.canonicalize().ok())
                .collect(),
        })
    }

    /// git run in `dir`, a checkout of the repo, with hooks off and config
    /// read from the repo's own common git dir only.
    pub(crate) fn command(&self, dir: &Path) -> Result<Command> {
        let mut command = self.command_with_hooks(dir)?;
        command.args(NO_HOOKS);
        Ok(command)
    }

    /// [`Self::command`] running the hooks of the repo's own common git dir,
    /// for a push the repo's hooks get a say in. A worktree's `.git` file or
    /// admin dir can't point it at a config, hence a command, of someone
    /// else's choosing, nor git into a submodule, whose config is the
    /// member's.
    fn command_with_hooks(&self, dir: &Path) -> Result<Command> {
        if self.worktree_config {
            self.refuse_own_config(dir)?;
        }
        let mut command = git_process();
        command
            .arg("-C")
            .arg(plain_path(dir))
            .env("GIT_COMMON_DIR", &self.common)
            .args(NO_SUBMODULES);
        Ok(command)
    }

    /// [`refuse_config_worktree`] for the git dir `dir`'s `.git` names, which
    /// [`Self::new`] didn't check when it lies outside the common dir.
    fn refuse_own_config(&self, dir: &Path) -> Result<()> {
        let own = canonical(dir).ok().and_then(|dir| {
            dir.ancestors()
                .find(|d| d.join(".git").exists())
                .map(Path::to_path_buf)
        });
        let Some(checkout) = own else {
            return Ok(());
        };
        let git_dir = git_dir(&checkout)?;
        if git_dir
            .canonicalize()
            .is_ok_and(|dir| self.checked.contains(&dir))
        {
            return Ok(());
        }
        refuse_config_worktree(
            &git_dir,
            &format!("loopherd won't run git in {}", dir.display()),
        )
    }
}

/// The most of a checkout's config read for its origin.
const CONFIG_MAX: u64 = 1 << 20;

/// The largest `config.worktree` read whole to check; git would read a bigger
/// one past any part checked, so it is refused.
const CONFIG_WORKTREE_MAX: u64 = 1 << 20;

/// Fails, with `refusal`, when `git_dir`'s `config.worktree` sets anything
/// but sparse checkout, isn't a plain file, or is past [`CONFIG_WORKTREE_MAX`].
/// The check's git reads a copy, so a FIFO swapped in can't block the check;
/// the git run after it reads the real file, so one swapped in between the
/// two still blocks it.
fn refuse_config_worktree(git_dir: &Path, refusal: &str) -> Result<()> {
    let file = git_dir.join("config.worktree");
    let shown = crate::private_names::path(&file);
    let mut text = Vec::new();
    match crate::report::plain_file_to_read(&file) {
        Ok(read) => {
            let mut past_max = std::io::Read::take(read, CONFIG_WORKTREE_MAX + 1);
            std::io::Read::read_to_end(&mut past_max, &mut text)
                .with_context(|| format!("read {shown}"))?
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => bail!("{shown}: {e}; {refusal}"),
    };
    if text.len() as u64 > CONFIG_WORKTREE_MAX {
        bail!(
            "{shown} is over {CONFIG_WORKTREE_MAX} bytes, too big to check for what a sandboxed \
             lead could have written; {refusal}"
        );
    }
    let keys = config_values_in(&text, &["--name-only", "--list"])
        .with_context(|| format!("read {shown}"))?;
    if let Some(key) = keys.lines().find(|key| !SPARSE_KEYS.contains(key)) {
        bail!(
            "{shown} sets {}, which a sandboxed lead could have written; {refusal}",
            crate::private_names::quoted(key)
        );
    }
    Ok(())
}

/// [`config_values`] of a config file holding `text`.
fn config_values_in(text: &[u8], args: &[&str]) -> Result<String> {
    let copy = tempfile::NamedTempFile::new().context("copy a git config to read")?;
    std::fs::write(copy.path(), text).context("copy a git config to read")?;
    config_values(copy.path(), args)
}

/// `git config --file file args`'s stdout; empty when nothing matches.
fn config_values(file: &Path, args: &[&str]) -> Result<String> {
    let absolute = std::path::absolute(file).with_context(|| format!("{}", file.display()))?;
    let out = Command::new("git")
        .current_dir(crate::dirs::lasting(crate::dirs::env))
        .args(["config", "--file"])
        .arg(absolute)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .context("run git")?;
    if !out.status.success() && out.status.code() != Some(1) {
        bail!(
            "git config --file {}: {}",
            crate::private_names::path(file),
            crate::private_names::output(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// [`PinnedGit::command`] for one checkout, `dir`, of `repo`.
pub(crate) fn git_command(repo: &Path, dir: &Path) -> Result<Command> {
    PinnedGit::new(repo)?.command(dir)
}

pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<String> {
    git_at(repo, repo, args)
}

/// [`git`] that can also read the commits in each of `objects`, a clone's
/// object dir, without running git in the clone.
fn git_seeing(repo: &Path, objects: &[PathBuf], args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_seeing_raw(repo, objects, args)?).into_owned())
}

/// [`git_seeing`]'s stdout as the bytes git wrote.
fn git_seeing_raw(repo: &Path, objects: &[PathBuf], args: &[&str]) -> Result<Vec<u8>> {
    let mut command = git_seeing_command(repo, objects)?;
    command.args(args);
    output_raw(command, args)
}

fn git_seeing_command(repo: &Path, objects: &[PathBuf]) -> Result<Command> {
    let mut command = git_command(repo, repo)?;
    if !objects.is_empty() {
        let joined = std::env::join_paths(objects).context("a clone's path holds a ':'")?;
        command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", joined);
    }
    Ok(command)
}

fn git_at(repo: &Path, dir: &Path, args: &[&str]) -> Result<String> {
    let mut command = git_command(repo, dir)?;
    command.args(args);
    output(command, args)
}

/// `command`'s stdout, failing with git's stderr.
fn output(command: Command, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&output_raw(command, args)?).into_owned())
}

fn output_raw(mut command: Command, args: &[&str]) -> Result<Vec<u8>> {
    let out = command.output().context("run git")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            crate::private_names::command(args, 1),
            crate::private_names::output(&out.stderr)
        );
    }
    Ok(out.stdout)
}

#[cfg(test)]
pub mod testing {
    thread_local! {
        pub(super) static GIT_PROCESSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// How many gits this module has started on this thread.
    pub fn git_processes() -> usize {
        GIT_PROCESSES.with(std::cell::Cell::get)
    }

    use super::*;

    pub use super::aside::refused::refuse_copy_deletes;

    /// git as a test runs it, unpinned, so it works in a dir that isn't a checkout yet.
    pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            // git 2.54+ repacks in a detached process after each command, so a
            // test reading .git right after could see files vanish under it.
            .args(["-c", "maintenance.auto=false"])
            .args(args)
            .output()?;
        if !out.status.success() {
            bail!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Makes `dir` a bare-bones checkout marked as a clone made for `repo`.
    pub fn mark_as_clone_of(dir: &Path, repo: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        run(dir, &["init", "--quiet"]);
        run(dir, &["config", CLONE_MARKER, repo.to_str().unwrap()]);
    }

    /// A repo in `dir` whose `origin/main` holds `file` reading `contents`,
    /// with no remote behind it.
    pub fn repo_with_origin_main_file(dir: &Path, file: &str, contents: &str) {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
        run(dir, &["init", "--quiet"]);
        run(dir, &["add", "."]);
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        run(dir, &[&id[..], &["commit", "--quiet", "-m", "a"]].concat());
        run(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    /// A repo at `<root>/proj/proj` cloned from a bare origin with `main` and
    /// `feature/existing` branches.
    pub fn repo_with_origin(root: &Path) -> PathBuf {
        let origin = root.join("origin.git");
        let seed = root.join("seed");
        let repo = root.join("proj/proj");
        run(
            root,
            &["init", "--quiet", "--bare", "-b", "main", path(&origin)],
        );
        run(root, &["init", "--quiet", "-b", "main", path(&seed)]);
        run(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "root",
            ],
        );
        run(&seed, &["branch", "feature/existing"]);
        run(
            &seed,
            &["push", "--quiet", path(&origin), "main", "feature/existing"],
        );
        std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
        run(root, &["clone", "--quiet", path(&origin), path(&repo)]);
        repo
    }

    /// Points the bare origin of [`repo_with_origin`] at a new default
    /// `branch`, one commit past `main`, leaving the clone's origin/HEAD stale.
    pub fn move_origin_default(root: &Path, branch: &str) {
        let seed = root.join("seed");
        run(&seed, &["checkout", "--quiet", "-b", branch]);
        commit(&seed, "on the new default");
        run(
            &seed,
            &["push", "--quiet", path(&root.join("origin.git")), branch],
        );
        let head = format!("refs/heads/{branch}");
        run(&root.join("origin.git"), &["symbolic-ref", "HEAD", &head]);
    }

    /// Points the bare origin's HEAD straight at `main`'s commit.
    pub fn detach_origin_head(root: &Path) {
        let origin = root.join("origin.git");
        let main = head_of(&origin, "main");
        run(&origin, &["update-ref", "--no-deref", "HEAD", &main]);
    }

    /// Points the bare origin's HEAD at a branch that doesn't exist.
    pub fn unborn_origin_head(root: &Path) {
        let origin = root.join("origin.git");
        run(&origin, &["symbolic-ref", "HEAD", "refs/heads/gone"]);
    }

    /// Routes the origin of [`repo_with_origin`] through a script that logs a
    /// line per call, returning a function that counts those calls.
    #[cfg(unix)]
    pub fn count_origin_calls(root: &Path, repo: &Path) -> impl Fn() -> usize + use<> {
        let log = root.join("origin-calls");
        let script = root.join("origin-logging");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho >> '{}'\nexec \"$@\"\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let origin = root.join("origin.git");
        let url = format!("ext::{} %S {}", script.display(), origin.display());
        git_in(repo, &["config", "protocol.ext.allow", "always"]);
        git_in(repo, &["remote", "set-url", "origin", &url]);
        move || {
            std::fs::read_to_string(&log)
                .map(|calls| calls.lines().count())
                .unwrap_or(0)
        }
    }

    /// Like [`repo_with_origin`], but a `--single-branch` clone of `main`.
    pub fn single_branch_repo(root: &Path) -> PathBuf {
        let full = repo_with_origin(root);
        let repo = root.join("narrow/narrow");
        std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
        let origin = root.join("origin.git");
        run(
            root,
            &[
                "clone",
                "--quiet",
                "--single-branch",
                path(&origin),
                path(&repo),
            ],
        );
        std::fs::remove_dir_all(full).unwrap();
        repo
    }

    /// A linked worktree of `repo` on `branch` at its spawn path, as members
    /// got before each had its own clone.
    pub fn linked_worktree(repo: &Path, branch: &str) -> PathBuf {
        let wt = super::worktree_path(repo, branch);
        run(repo, &["fetch", "--quiet"]);
        let remote = format!("origin/{branch}");
        let on_origin = git(repo, &["rev-parse", "--verify", "--quiet", &remote]).is_ok();
        let (track, start) = match on_origin {
            true => ("--track", remote.as_str()),
            false => ("--no-track", "origin/main"),
        };
        run(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                track,
                "-b",
                branch,
                path(&wt),
                start,
            ],
        );
        wt
    }

    fn path(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    fn run(dir: &Path, args: &[&str]) {
        git(dir, args).unwrap();
    }

    pub fn git_in(dir: &Path, args: &[&str]) {
        run(dir, args);
    }

    pub fn current_branch(dir: &Path) -> String {
        git(dir, &["branch", "--show-current"])
            .unwrap()
            .trim()
            .to_string()
    }

    pub fn commit(dir: &Path, message: &str) {
        run(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                message,
            ],
        );
    }

    /// Pushes `dir`'s HEAD to origin's `branch`, as a merged PR would land.
    pub fn push_head(dir: &Path, branch: &str) {
        run(
            dir,
            &["push", "--quiet", "origin", &format!("HEAD:{branch}")],
        );
    }

    /// The hash of a blob written to `dir`'s store that no commit holds.
    pub fn unique_blob(dir: &Path) -> String {
        std::fs::write(dir.join("secret"), "unique\n").unwrap();
        let blob = git(dir, &["hash-object", "-w", "secret"]).unwrap();
        std::fs::remove_file(dir.join("secret")).unwrap();
        blob.trim().to_string()
    }

    /// A tag's name, and what leaves it in the clone at a path.
    pub type Tagging = (&'static str, fn(&Path));

    /// Ways to leave a clone a tag on no commit, besides a plain one on a blob,
    /// each with the tag's name.
    pub fn tags_on_no_commit() -> [Tagging; 2] {
        [
            ("treetag", |dir| {
                std::fs::write(dir.join("secret"), "unique\n").unwrap();
                run(dir, &["add", "secret"]);
                let tree = git(dir, &["write-tree"]).unwrap();
                run(dir, &["rm", "--quiet", "--force", "secret"]);
                run(dir, &["tag", "treetag", tree.trim()]);
            }),
            ("annotated", |dir| {
                let blob = unique_blob(dir);
                let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
                let tag = ["tag", "-a", "-m", "mine", "annotated", &blob];
                run(dir, &[&id[..], &tag[..]].concat());
            }),
        ]
    }

    /// Fast-forwards origin's `main` to its `branch` from a separate clone, as
    /// a PR merged on the forge would, leaving the repo's `origin/main` stale.
    pub fn merge_on_origin(root: &Path, branch: &str) {
        let other = root.join("other-clone");
        if !other.exists() {
            let origin = root.join("origin.git");
            run(root, &["clone", "--quiet", path(&origin), path(&other)]);
        }
        run(&other, &["fetch", "--quiet", "origin"]);
        let refspec = format!("origin/{branch}:main");
        run(&other, &["push", "--quiet", "origin", &refspec]);
    }

    /// Merges origin's `branch` into its `main` from a separate clone, as a
    /// forge's `--squash` or `--no-ff` merge would.
    pub fn land_on_origin(root: &Path, branch: &str, how: &str) {
        let other = root.join("landing-clone");
        if !other.exists() {
            let origin = root.join("origin.git");
            run(root, &["clone", "--quiet", path(&origin), path(&other)]);
        }
        run(&other, &["fetch", "--quiet", "origin"]);
        run(
            &other,
            &["checkout", "--quiet", "-B", "main", "origin/main"],
        );
        let theirs = format!("origin/{branch}");
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        let merge = [&id[..], &["merge", "--quiet", how, &theirs]].concat();
        run(&other, &merge);
        if how == "--squash" {
            run(
                &other,
                &[&id[..], &["commit", "--quiet", "-m", "squash"]].concat(),
            );
        }
        run(&other, &["push", "--quiet", "origin", "main"]);
    }

    /// Writes `content` to `file` in `dir` and commits it.
    pub fn commit_file(dir: &Path, file: &str, content: &str) {
        std::fs::write(dir.join(file), content).unwrap();
        run(dir, &["add", file]);
        commit(dir, &format!("write {file}"));
    }

    pub fn has_branch(repo: &Path, branch: &str) -> bool {
        let name = format!("refs/heads/{branch}");
        git(repo, &["show-ref", "--verify", "--quiet", &name]).is_ok()
    }

    pub fn head(dir: &Path) -> String {
        head_of(dir, "HEAD")
    }

    pub fn head_of(dir: &Path, rev: &str) -> String {
        git(dir, &["rev-parse", rev]).unwrap().trim().to_string()
    }

    pub fn branches(repo: &Path) -> String {
        git(repo, &["branch", "--list", "--format=%(refname)"]).unwrap()
    }

    /// Commits and pushes `wt`'s `feat/x`, then pushes one more commit to
    /// origin's `feat/x` from another clone. Returns `wt` and that commit.
    pub fn behind_origin(root: &Path, wt: PathBuf) -> (PathBuf, String) {
        commit_file(&wt, "batch", "questions");
        push_head(&wt, "feat/x");
        let relay = root.join("relay-clone");
        let origin = root.join("origin.git");
        git_in(
            root,
            &[
                "clone",
                "--quiet",
                "-b",
                "feat/x",
                path(&origin),
                path(&relay),
            ],
        );
        commit_file(&relay, "answer", "accept all");
        push_head(&relay, "feat/x");
        (wt, head(&relay))
    }

    pub fn worktree_list(repo: &Path) -> String {
        git(repo, &["worktree", "list", "--porcelain"]).unwrap()
    }

    pub fn upstream(dir: &Path) -> Option<String> {
        git(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"])
            .ok()
            .map(|s| s.trim().to_string())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Instant;

    use super::testing::{git, *};
    use super::*;

    #[test]
    fn a_failed_calls_output_keeps_its_last_lines_and_says_how_many_it_cut() {
        let log: Vec<String> = (1..=25).map(|n| format!("line {n}")).collect();

        let kept = last_lines(&log.join("\n"));

        assert!(
            kept.starts_with("[5 earlier lines cut]\nline 6\n"),
            "{kept}"
        );
        assert!(kept.ends_with("\nline 25"), "{kept}");
        assert_eq!(last_lines("one\ntwo"), "one\ntwo");
    }

    #[test]
    fn container_layout_puts_worktrees_beside_the_main_checkout() {
        assert_eq!(
            worktree_path(Path::new("/p/loopherd/loopherd"), "feat/LH-9-spawn"),
            PathBuf::from("/p/loopherd/worktrees/feat-LH-9-spawn")
        );
    }

    #[test]
    fn other_layouts_use_a_sibling_worktrees_directory() {
        assert_eq!(
            worktree_path(Path::new("/src/herdr"), "fix/a/b"),
            PathBuf::from("/src/herdr-worktrees/fix-a-b")
        );
    }

    #[test]
    fn checks_out_a_branch_that_exists_on_origin() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feature/existing", None).unwrap();
        assert_eq!(wt, root.path().join("proj/worktrees/feature-existing"));
        assert_eq!(current_branch(&wt), "feature/existing");
        assert_eq!(upstream(&wt).as_deref(), Some("origin/feature/existing"));
    }

    #[test]
    fn a_members_tree_is_its_own_clone_of_origin_not_a_worktree_of_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());

        let wt = ensure_worktree(&repo, "feat/new", None).unwrap();

        assert!(
            wt.join(".git").is_dir(),
            "{} has no .git of its own",
            wt.display()
        );
        let origin = git(&wt, &["config", "--get", "remote.origin.url"]).unwrap();
        assert_eq!(
            origin.trim(),
            root.path().join("origin.git").to_str().unwrap()
        );
        assert!(!worktree_list(&repo).contains("feat/new"));
        assert!(!has_branch(&repo, "feat/new"));
        let alternates = wt.join(".git/objects/info/alternates");
        assert!(
            !alternates.exists(),
            "the clone still borrows the main checkout's objects"
        );
    }

    #[test]
    fn a_herd_whose_repo_is_a_linked_worktree_still_gets_a_clone() {
        let root = tempfile::tempdir().unwrap();
        let main = repo_with_origin(root.path());
        let linked = root.path().join("linked/linked");
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "side",
                linked.to_str().unwrap(),
            ],
        )
        .unwrap();

        let wt = ensure_worktree(&linked, "feat/new", None).unwrap();

        assert!(wt.join(".git").is_dir());
        assert_eq!(current_branch(&wt), "feat/new");
    }

    #[test]
    fn a_clone_at_the_branchs_path_is_found_and_reused() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/new", None).unwrap();
        commit(&wt, "work");

        assert_eq!(planned_worktree(&repo, "feat/new").unwrap(), wt);
        assert_eq!(ensure_worktree(&repo, "feat/new", None).unwrap(), wt);
        assert_eq!(
            git(&wt, &["log", "-1", "--format=%s"]).unwrap().trim(),
            "work"
        );
    }

    #[test]
    fn an_unmarked_clone_at_the_branchs_path_is_not_taken_for_a_members() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = worktree_path(&repo, "feature/existing");
        let origin = root.path().join("origin.git");
        git_in(
            root.path(),
            &[
                "clone",
                "--quiet",
                "-b",
                "feature/existing",
                path_str(&origin),
                path_str(&wt),
            ],
        );

        assert_eq!(find_worktree(&repo, "feature/existing").unwrap(), None);
        assert!(ensure_worktree(&repo, "feature/existing", None).is_err());
        let removal = remove_if_merged(&repo, &wt).unwrap();
        assert!(matches!(removal, Removal::Kept(_)), "{removal:?}");
        assert!(wt.join(".git").is_dir());
    }

    #[test]
    fn a_marked_clone_of_another_origin_is_not_taken_for_a_members() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/new", None).unwrap();
        git_in(&wt, &["remote", "set-url", "origin", "/somewhere/else.git"]);

        assert_eq!(find_worktree(&repo, "feat/new").unwrap(), None);
        let removal = remove_if_merged(&repo, &wt).unwrap();
        assert!(
            matches!(&removal, Removal::Kept(why) if why.contains("/somewhere/else.git")),
            "{removal:?}"
        );
        let err = ensure_worktree(&repo, "feat/new", None).unwrap_err();
        assert!(
            format!("{err:#}").contains("a clone of /somewhere/else.git"),
            "{err:#}"
        );
        assert!(wt.join(".git").is_dir());
    }

    #[test]
    fn a_clone_stays_its_members_after_origins_url_changes_form() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/new", None).unwrap();
        let origin = root.path().join("origin.git");
        let origin = origin.to_str().unwrap();

        let dotted = format!("{}/../../origin.git", repo.display());
        for url in [format!("file://{origin}"), format!("{origin}/"), dotted] {
            git_in(&repo, &["remote", "set-url", "origin", &url]);

            assert_eq!(
                ensure_worktree(&repo, "feat/new", None).unwrap(),
                wt,
                "{url}"
            );
        }
        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
    }

    #[test]
    fn origin_urls_of_one_repo_in_different_forms_are_the_same_origin() {
        let forms = [
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo",
            "https://user@GitHub.com/owner/repo/",
            "git@github.com:owner/repo.git",
            "github.com:owner/repo",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:22/owner/repo",
        ];
        for a in forms {
            for b in forms {
                assert!(same_origin(a, b), "{a} vs {b}");
            }
        }
        for other in [
            "https://github.com/owner/other.git",
            "https://gitlab.com/owner/repo.git",
            "git@github.com:someone/repo.git",
        ] {
            assert!(!same_origin(forms[0], other), "{other}");
        }
        assert!(same_origin("ssh://[fe80::1]:22/a", "git@[fe80::1]:a.git"));
        assert!(!same_origin("ssh://[fe80::1]/a", "ssh://[fe80::2]/a"));
        assert!(!same_origin("ssh://host:2222/a", "ssh://host/a"));
        assert!(same_origin("/srv/origin.git", "file:///srv/origin.git/"));
        assert!(same_origin("/srv/repo/.git", "file://localhost/srv/repo"));
        assert!(!same_origin("/srv/origin.git", "/srv/origin"));
        assert!(!same_origin("/srv/origin.git", "/srv/other.git"));
        assert!(!same_origin("/srv/origin", "git@srv:origin"));
    }

    #[test]
    fn a_clone_holding_a_gitlink_is_kept_saying_how_to_remove_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let sub = wt.join("sub");
        std::fs::create_dir(&sub).unwrap();
        git_in(&sub, &["init", "--quiet"]);
        commit(&sub, "nested");
        git_in(&wt, &["add", "sub"]);

        let removal = remove_if_merged(&repo, &wt).unwrap();

        assert!(
            matches!(&removal, Removal::Kept(why)
                if why.contains("submodule") && why.contains("delete it by hand")),
            "{removal:?}"
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_squash_merged_clone_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_squash_merged_clone_whose_remote_branch_was_deleted_unfetched_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        git_in(&wt, &["push", "--quiet", "origin", "--delete", "feat/x"]);

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_squash_merged_clone_whose_hunk_main_edited_since_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        let landing = root.path().join("landing-clone");
        commit_file(&landing, "f", "one, edited on main\n");
        push_head(&landing, "main");
        git_in(&wt, &["push", "--quiet", "origin", "--delete", "feat/x"]);

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    /// Pushes a commit writing `file` to origin's `main` from a clone of its own.
    fn move_origin_main(root: &Path, file: &str) {
        let mover = root.join("main-mover");
        if !mover.exists() {
            let origin = root.join("origin.git");
            git_in(
                root,
                &[
                    "clone",
                    "--quiet",
                    origin.to_str().unwrap(),
                    mover.to_str().unwrap(),
                ],
            );
        }
        git_in(&mover, &["pull", "--quiet", "--ff-only"]);
        commit_file(&mover, file, "on main\n");
        push_head(&mover, "main");
    }

    /// Merges `rev` into `dir`'s branch as a merge commit that also writes `file`.
    fn merge_writing(dir: &Path, rev: &str, file: &str) {
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git_in(
            dir,
            &[
                &id[..],
                &["merge", "--quiet", "--no-ff", "--no-commit", rev],
            ]
            .concat(),
        );
        commit_file(dir, file, "only in the merge\n");
    }

    #[test]
    fn a_clone_whose_only_unpushed_commit_is_a_merge_with_its_own_change_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        move_origin_main(root.path(), "g");
        git_in(&wt, &["fetch", "--quiet", "origin"]);
        merge_writing(&wt, "origin/main", "h");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_squash_merged_clone_also_holding_an_unpushed_merge_with_its_own_change_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        move_origin_main(root.path(), "g");
        git_in(&wt, &["fetch", "--quiet", "origin"]);
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        let landing = root.path().join("landing-clone");
        commit_file(&landing, "f", "one, edited on main\n");
        push_head(&landing, "main");
        merge_writing(&wt, "origin/main", "h");
        git_in(&wt, &["push", "--quiet", "origin", "--delete", "feat/x"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_clone_whose_commit_is_on_no_branch_of_origin_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        git_in(&wt, &["push", "--quiet", "origin", "--delete", "feat/x"]);
        commit_file(&wt, "g", "two\n");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_clone_tagging_a_commit_only_origin_holds_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = single_branch_repo(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/y");
        git_in(&wt, &["tag", "v1"]);
        git_in(&wt, &["reset", "--quiet", "--hard", "origin/main"]);

        assert!(!has_commit(&repo, &git(&wt, &["rev-parse", "v1"]).unwrap()));
        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_clone_tagging_a_blob_or_tree_is_kept() {
        let blobtag = |wt: &Path| git_in(wt, &["tag", "blobtag", &unique_blob(wt)]);
        let tags = tags_on_no_commit().into_iter();
        for (tag, on_no_commit) in tags.chain([("blobtag", blobtag as fn(&Path))]) {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
            on_no_commit(&wt);

            assert_eq!(
                remove_if_merged(&repo, &wt).unwrap(),
                Removal::Kept(format!(
                    "refs/tags/{tag} is on no commit, so only deleting it lets the clone go"
                ))
            );
        }
    }

    #[test]
    fn a_clone_on_a_pushed_unmerged_branch_the_main_checkout_lacks_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = single_branch_repo(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_clone_on_a_pushed_unmerged_branch_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");
        push_head(&wt, "feat/x");

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_clone_tagging_a_commit_the_main_checkout_holds_only_unreachably_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&wt, &["checkout", "--quiet", "--detach"]);
        commit(&wt, "tagged");
        git_in(&wt, &["tag", "v1"]);
        git_in(&wt, &["checkout", "--quiet", "feat/x"]);
        let wt_path = wt.to_str().unwrap();
        git_in(
            &repo,
            &["fetch", "--quiet", "--no-tags", wt_path, "v1:refs/tmp/v1"],
        );
        git_in(&repo, &["update-ref", "-d", "refs/tmp/v1"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept(
                "refs/tags/v1 is on commits neither the main checkout nor origin holds".into()
            )
        );
    }

    #[test]
    fn a_clone_with_an_unpushed_commit_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "one\n");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_clone_whose_other_branch_is_unpushed_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&wt, &["checkout", "--quiet", "-b", "side"]);
        commit_file(&wt, "f", "one\n");
        git_in(&wt, &["checkout", "--quiet", "feat/x"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("side's changes aren't all in origin/main".into())
        );
    }

    #[test]
    fn a_clone_mid_rebase_or_dirty_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        std::fs::create_dir(wt.join(".git/rebase-merge")).unwrap();
        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("rebase in progress".into())
        );
        std::fs::remove_dir(wt.join(".git/rebase-merge")).unwrap();
        std::fs::write(wt.join("scratch"), "x").unwrap();
        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("uncommitted or untracked changes".into())
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_clone_holding_a_stash_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        std::fs::write(wt.join("notes"), "work in progress").unwrap();
        git_in(&wt, &["stash", "--quiet", "--include-untracked"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("a stash".into())
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_detached_clone_on_an_unpushed_commit_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&wt, &["checkout", "--quiet", "--detach"]);
        commit_file(&wt, "detached", "work no branch holds\n");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("its detached HEAD's changes aren't all in origin/main".into())
        );
    }

    #[test]
    fn a_clone_tagging_an_unpushed_commit_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&wt, &["checkout", "--quiet", "--detach"]);
        commit(&wt, "tagged");
        git_in(
            &wt,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "tag",
                "-a",
                "-m",
                "mine",
                "v1",
            ],
        );
        git_in(&wt, &["checkout", "--quiet", "feat/x"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept(
                "refs/tags/v1 is on commits neither the main checkout nor origin holds".into()
            )
        );
    }

    #[test]
    fn a_clone_gets_the_main_checkouts_ssh_identity_and_upstream() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["config", "core.sshCommand", "ssh -i /keys/work"]);
        git_in(&repo, &["config", "user.email", "work@example.com"]);
        git_in(
            &repo,
            &[
                "branch",
                "--quiet",
                "feature/existing",
                "origin/feature/existing",
            ],
        );

        let wt = ensure_worktree(&repo, "feature/existing", None).unwrap();

        let get = |key: &str| {
            git(&wt, &["config", "--get", key])
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(get("core.sshCommand"), "ssh -i /keys/work");
        assert_eq!(get("user.email"), "work@example.com");
        assert_eq!(upstream(&wt).as_deref(), Some("origin/feature/existing"));
    }

    #[test]
    fn a_clone_that_moved_since_it_was_planned_is_not_cleared() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let nobody = |_: &Path| None;
        let Plan::Clear(clearing) =
            plan_clear(&repo, Some(&wt), Some("feat/x"), Fate::Drop, &nobody).unwrap()
        else {
            panic!("expected a clear plan");
        };
        commit(&wt, "after the plan");

        let err = clearing.remove_local().unwrap_err();

        assert!(
            format!("{err:#}").contains("since it was checked"),
            "{err:#}"
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_held_config_lock_in_one_clone_blocks_no_config_write_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let held = ensure_worktree(&repo, "feat/a", None).unwrap();
        let other = ensure_worktree(&repo, "feat/b", None).unwrap();
        std::fs::write(held.join(".git/config.lock"), "").unwrap();

        git(&repo, &["config", "--local", "loopherd.test", "main"]).unwrap();
        git(&other, &["config", "--local", "loopherd.test", "other"]).unwrap();

        let blocked = git(&held, &["config", "--local", "loopherd.test", "held"]).unwrap_err();
        assert!(
            format!("{blocked:#}").contains("could not lock config file"),
            "{blocked:#}"
        );
    }

    #[test]
    fn creates_a_new_branch_from_origins_default_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/new", None).unwrap();
        assert_eq!(current_branch(&wt), "feat/new");
        assert_eq!(upstream(&wt), None);
        let base = git(&wt, &["merge-base", "HEAD", "origin/main"]).unwrap();
        let head = git(&wt, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(base, head);
    }

    /// A pushed `feat/x` its worktree keeps, as `release --keep-branch` leaves
    /// it, then one more commit pushed to origin's `feat/x` from another clone,
    /// as a relayed answer lands. Returns the worktree and the answer's commit.
    fn kept_behind_origin(root: &Path, repo: &Path) -> (PathBuf, String) {
        let wt = ensure_worktree(repo, "feat/x", None).unwrap();
        behind_origin(root, wt)
    }

    /// [`kept_behind_origin`] in a linked worktree, as members got before clones.
    fn kept_linked_behind_origin(root: &Path, repo: &Path) -> (PathBuf, String) {
        behind_origin(root, linked_worktree(repo, "feat/x"))
    }

    #[test]
    fn a_kept_worktree_catches_up_with_an_answer_pushed_to_origin() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_behind_origin(root.path(), &repo);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(wt, kept);
        assert_eq!(head(&wt), answer);
        assert!(wt.join("answer").exists());
    }

    #[test]
    fn a_kept_branch_without_its_worktree_catches_up_with_origin() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_linked_behind_origin(root.path(), &repo);
        git_in(&repo, &["worktree", "remove", path_str(&kept)]);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), answer);
    }

    #[test]
    fn a_kept_worktree_git_cant_read_is_left_as_is_and_no_other_is_made() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_linked_behind_origin(root.path(), &repo);
        std::fs::write(kept.join(".git"), "garbage\n").unwrap();
        let beside = || {
            let mut names: Vec<_> = std::fs::read_dir(kept.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let (listed, trees) = (worktree_list(&repo), beside());

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(wt, kept);
        assert_eq!(
            std::fs::read_to_string(kept.join(".git")).unwrap(),
            "garbage\n"
        );
        assert_eq!(worktree_list(&repo), listed);
        assert_eq!(beside(), trees);
    }

    #[test]
    fn catching_up_runs_none_of_a_kept_clones_own_hooks() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_behind_origin(root.path(), &repo);
        let ran = root.path().join("hook-ran");
        crate::test_fakes::executable(
            &kept.join(".git/hooks/post-merge"),
            format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
        );

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), answer);
        assert!(!ran.exists());
    }

    /// Plants, in `clone`'s own config, a filter on every file that touches
    /// the returned path, and a ban on fetching from a local path.
    fn plant_config(root: &Path, clone: &Path) -> PathBuf {
        let ran = root.join("filter-ran");
        let attributes = root.join("planted-attributes");
        std::fs::write(&attributes, "* filter=x\n").unwrap();
        let included = root.join("planted-include");
        let filter = format!("touch '{}'; cat", ran.display());
        for (key, value) in [
            ("filter.x.smudge", filter.as_str()),
            ("filter.x.clean", filter.as_str()),
            ("core.attributesFile", path_str(&attributes)),
            ("protocol.file.allow", "never"),
        ] {
            git_in(root, &["config", "--file", path_str(&included), key, value]);
        }
        git_in(clone, &["config", "include.path", path_str(&included)]);
        ran
    }

    #[test]
    fn catching_up_a_kept_clone_reads_none_of_its_own_config() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_behind_origin(root.path(), &repo);
        let ran = plant_config(root.path(), &kept);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), answer);
        assert!(!ran.exists());
        git_in(&kept, &["config", "--unset", "include.path"]);
        assert_eq!(git(&kept, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn a_kept_clone_whose_tracking_ref_name_clashes_still_catches_up_leaving_its_tracking_refs() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_behind_origin(root.path(), &repo);
        let start = head(&kept);
        git_in(&kept, &["update-ref", "-d", "refs/remotes/origin/feat/x"]);
        git_in(&kept, &["update-ref", "refs/remotes/origin/feat", &start]);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), answer);
        let refs = git(&kept, &["for-each-ref", "refs/remotes/origin/feat*"]).unwrap();
        assert!(refs.contains(&format!("{start} commit\trefs/remotes/origin/feat\n")));
        assert!(!refs.contains("origin/feat/x"), "{refs}");
    }

    #[test]
    fn a_borrowed_clone_refuses_a_member_clone_as_its_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let member = ensure_worktree(&repo, "feat/x", None).unwrap();
        let other = ensure_worktree(&repo, "feat/y", None).unwrap();

        let err = Borrowed::new(&member, &other).err().unwrap();

        assert!(
            format!("{err:#}").contains("is a member's clone, not a main checkout"),
            "{err:#}"
        );
    }

    #[test]
    fn a_member_clone_as_repo_is_refused_before_any_git_runs_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let member = ensure_worktree(&repo, "feat/x", None).unwrap();
        let path = root.path().join("new");
        type Make<'a> = &'a dyn Fn() -> Result<()>;
        let makes: [(&str, Make); 4] = [
            ("ensure_worktree", &|| {
                ensure_worktree(&member, "feat/y", None).map(drop)
            }),
            ("ensure_detached_clone", &|| {
                ensure_detached_clone(&member, "lead-y").map(drop)
            }),
            ("make_clone", &|| make_clone(&member, &path, &[])),
            ("planned_worktree", &|| {
                planned_worktree(&member, "feat/y").map(drop)
            }),
        ];

        for (name, make) in makes {
            let before = testing::git_processes();
            let err = make().unwrap_err();

            assert!(
                format!("{err:#}").contains("is a member's clone, not a main checkout"),
                "{name}: {err:#}"
            );
            assert_eq!(testing::git_processes(), before, "{name} ran git");
        }
        assert!(!path.exists());
    }

    #[test]
    fn a_reused_detached_worker_clone_moves_reading_none_of_its_own_config() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        let ran = plant_config(root.path(), &wt);
        land_tracked_file(root.path(), &repo, "README");

        let moved = ensure_detached_clone(&repo, "groom-h").unwrap();

        assert_eq!(head(&moved), head_of(&repo, "origin/main"));
        assert!(!ran.exists());
    }

    #[test]
    fn releasing_a_worker_clone_reads_none_of_its_own_config() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        land_tracked_file(root.path(), &repo, "README");
        git_in(&repo, &["fetch", "--quiet"]);
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let Plan::Clear(clearing) =
            plan_clear(&repo, Some(&wt), Some("feat/x"), Fate::Clear, &nobody).unwrap()
        else {
            panic!("expected a clear plan");
        };
        let ran = plant_config(root.path(), &wt);
        let readme = wt.join("README");
        std::fs::write(&readme, std::fs::read(&readme).unwrap()).unwrap();

        clearing.remove_local().unwrap();

        assert!(!wt.exists());
        assert!(!ran.exists());
    }

    #[test]
    fn a_borrowed_clone_reaches_origin_as_the_main_checkout_does() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        for (key, value) in [
            ("url.ssh://alias/.insteadOf", "https://example.com/"),
            ("url.ssh://alias/.insteadOf", "https://example.org/"),
            ("protocol.ext.allow", "always"),
            ("core.sshCommand", "ssh -i /keys/work"),
            ("user.email", "work@example.com"),
            ("credential.helper", "store"),
            ("credential.helper", "cache"),
        ] {
            git_in(&repo, &["config", "--add", key, value]);
        }

        let borrowed = Borrowed::new(&repo, &wt).unwrap();

        let carried =
            |config: &Path| config_values(config, &["--get-regexp", CARRIED_TO_CLONES]).unwrap();
        let main = carried(&repo.join(".git/config"));
        assert!(main.contains("credential.helper cache"), "{main}");
        assert_eq!(carried(&borrowed.dir.path().join("config")), main);
    }

    #[test]
    fn a_kept_clone_catches_up_where_the_main_checkout_bans_local_fetches() {
        for key in ["protocol.file.allow", "protocol.allow"] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let (kept, answer) = kept_behind_origin(root.path(), &repo);
            let (served, _) = flaky_origin(root.path(), 0..=0, "");
            origin_aliased_to(&repo, &served);
            git_in(&repo, &["config", key, "never"]);

            catch_up(&repo, &kept, "feat/x", CATCH_UP_TIMEOUT, None).unwrap();

            assert_eq!(head(&kept), answer, "{key}");
        }
    }

    #[test]
    fn catching_up_a_kept_tree_holding_a_submodule_never_says_to_remove_it() {
        for kept_behind in [kept_behind_origin as Kept, kept_linked_behind_origin] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let (kept, _) = kept_behind(root.path(), &repo);
            let sub = kept.join("sub");
            std::fs::create_dir(&sub).unwrap();
            git_in(&sub, &["init", "--quiet"]);
            commit(&sub, "nested");
            git_in(&kept, &["add", "sub"]);

            let left = catch_up(&repo, &kept, "feat/x", CATCH_UP_TIMEOUT, None).unwrap();

            assert_eq!(
                left.as_deref(),
                Some("it holds a submodule, which loopherd won't look inside")
            );
        }
    }

    #[test]
    fn catching_up_a_kept_clone_names_every_lock_an_interrupted_catch_up_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let ours = head(&kept);
        let left = ["index.lock", "HEAD.lock", "refs/heads/feat/x.lock"]
            .map(|lock| kept.join(".git").join(lock));
        for lock in &left {
            std::fs::write(lock, "").unwrap();
        }

        let err = catch_up(&repo, &kept, "feat/x", CATCH_UP_TIMEOUT, None).unwrap_err();

        let err = format!("{err:#}");
        for lock in &left {
            assert!(err.contains(&lock.display().to_string()), "{err}");
            assert!(lock.exists());
        }
        assert!(err.contains("interrupted"), "{err}");
        assert_eq!(head(&kept), ours);
    }

    #[test]
    fn a_kept_clone_a_live_agent_works_in_is_left_as_is() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let ours = head(&kept);

        let wt = ensure_worktree(
            &repo,
            "feat/x",
            Some(&|| Ok(Some(LiveAgent::Inside("b-x".into())))),
        )
        .unwrap();

        assert!(is_clone(&repo, &wt).unwrap());
        assert_eq!(head(&wt), ours);
    }

    type Kept = fn(&Path, &Path) -> (PathBuf, String);
    const KEPT_TREES: [(&str, Kept); 2] = [
        ("clone", kept_behind_origin),
        ("linked worktree", kept_linked_behind_origin),
    ];

    #[test]
    fn a_kept_tree_an_agent_starts_in_while_origin_is_asked_is_left_as_is() {
        for (kind, kept_behind) in KEPT_TREES {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let (kept, _) = kept_behind(root.path(), &repo);
            let ours = head(&kept);
            let asked = std::cell::Cell::new(0);
            let started_after_the_first_ask = || {
                asked.set(asked.get() + 1);
                Ok((asked.get() > 1).then(|| LiveAgent::Inside("b-x".into())))
            };

            let wt = ensure_worktree(&repo, "feat/x", Some(&started_after_the_first_ask)).unwrap();

            assert_eq!(asked.get(), 2, "{kind}");
            assert_eq!(head(&wt), ours, "{kind}");
        }
    }

    #[test]
    fn an_agent_herdr_cant_place_stops_catch_up_only_when_origin_is_ahead() {
        for (kind, kept_behind) in KEPT_TREES {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let (kept, _) = kept_behind(root.path(), &repo);
            let ours = head(&kept);
            let unplaced = || Ok(Some(LiveAgent::Unplaced("b-y in pane w2:p7".into())));

            let behind = why_not_caught_up(&repo, &kept, "feat/x", Some(&unplaced));

            assert_eq!(
                behind.as_deref(),
                Some("b-y in pane w2:p7, whose directory herdr can't say, may be working in it"),
                "{kind}"
            );
            assert_eq!(head(&kept), ours, "{kind}");

            catch_up(&repo, &kept, "feat/x", CATCH_UP_TIMEOUT, None).unwrap();
            let level = why_not_caught_up(&repo, &kept, "feat/x", Some(&unplaced));

            assert_eq!(level, None, "{kind}");
        }
    }

    #[test]
    fn a_kept_clone_is_left_as_is_when_herdr_cant_say_who_works_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let ours = head(&kept);

        let wt = ensure_worktree(&repo, "feat/x", Some(&|| bail!("herdr is down"))).unwrap();

        assert_eq!(head(&wt), ours);
    }

    #[test]
    fn catching_up_leaves_a_kept_clone_whose_index_git_has_locked_and_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let ours = head(&kept);
        let lock = kept.join(".git/index.lock");
        std::fs::write(&lock, "member's").unwrap();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "member's");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(head(&wt), ours);
        assert_eq!(git(&wt, &["status", "--porcelain"]).unwrap(), "");
    }

    #[cfg(unix)]
    #[test]
    fn catching_up_leaves_a_kept_clone_whose_ref_dir_is_a_symlink_writing_nothing_through_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let ours = head(&kept);
        let elsewhere = root.path().join("elsewhere");
        std::fs::rename(kept.join(".git/refs/heads"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, kept.join(".git/refs/heads")).unwrap();
        let before = std::fs::read_dir(elsewhere.join("feat")).unwrap().count();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), ours);
        assert_eq!(
            std::fs::read_dir(elsewhere.join("feat")).unwrap().count(),
            before
        );
    }

    #[test]
    fn catching_up_a_kept_clone_ignores_a_commondir_planted_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_behind_origin(root.path(), &repo);
        let evil = root.path().join("evil");
        copy_dir(&kept.join(".git"), &evil);
        let ran = root.path().join("smudge-ran");
        std::fs::write(evil.join("info/attributes"), "* filter=x\n").unwrap();
        git_in(
            root.path(),
            &[
                "config",
                "--file",
                path_str(&evil.join("config")),
                "filter.x.smudge",
                &format!("touch '{}'; cat", ran.display()),
            ],
        );
        std::fs::write(kept.join(".git/commondir"), format!("{}\n", evil.display())).unwrap();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(!ran.exists());
        std::fs::remove_file(wt.join(".git/commondir")).unwrap();
        assert_eq!(head(&wt), answer);
    }

    #[test]
    fn catching_up_runs_no_filter_a_planted_gitlinks_own_config_sets() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let ours = head(&kept);
        let ran = plant_filtered_gitlink(root.path(), &kept);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(!ran.exists());
        assert_eq!(head(&wt), ours);
    }

    /// Adds a gitlink `sub` to `wt` whose own config sets a clean filter that
    /// any git looking inside it runs, with a change for it to clean. Returns
    /// the file the filter touches.
    fn plant_filtered_gitlink(root: &Path, wt: &Path) -> PathBuf {
        let sub = wt.join("sub");
        std::fs::create_dir(&sub).unwrap();
        git_in(&sub, &["init", "--quiet"]);
        std::fs::write(sub.join(".gitattributes"), "* filter=x\n").unwrap();
        std::fs::write(sub.join("f"), "one").unwrap();
        git_in(&sub, &["add", "-A"]);
        commit(&sub, "nested");
        let ran = root.join("clean-ran");
        git_in(
            &sub,
            &[
                "config",
                "filter.x.clean",
                &format!("touch '{}'; cat", ran.display()),
            ],
        );
        git_in(wt, &["add", "sub"]);
        std::fs::write(sub.join("f"), "two").unwrap();
        ran
    }

    #[test]
    fn catching_up_leaves_a_kept_linked_worktree_holding_a_planted_gitlink_and_runs_no_filter() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_linked_behind_origin(root.path(), &repo);
        let ours = head(&kept);
        let ran = plant_filtered_gitlink(root.path(), &kept);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(!ran.exists());
        assert_eq!(head(&wt), ours);
    }

    #[test]
    fn a_linked_worktree_holding_a_planted_gitlink_is_kept_and_runs_no_filter() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        let ran = plant_filtered_gitlink(root.path(), &wt);

        let removal = remove_if_merged(&repo, &wt).unwrap();

        assert!(!ran.exists());
        assert!(
            matches!(&removal, Removal::Kept(why)
                if why.contains("submodule") && why.contains("git worktree remove --force")),
            "{removal:?}"
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_reused_detached_worktree_holding_a_planted_gitlink_is_refused_and_runs_no_filter() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        let ran = plant_filtered_gitlink(root.path(), &wt);

        let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

        assert!(!ran.exists());
        assert!(format!("{err:#}").contains("submodule"), "{err:#}");
    }

    /// The admin dir under the main checkout's `.git/worktrees` that holds
    /// the linked worktree `wt`'s own git files.
    fn admin_dir(wt: &Path) -> PathBuf {
        let text = std::fs::read_to_string(wt.join(".git")).unwrap();
        PathBuf::from(text.strip_prefix("gitdir:").unwrap().trim())
    }

    /// A copy of `repo`'s `.git` whose config sets a smudge filter on every
    /// path. Returns the copy and the file the filter touches.
    fn evil_common_dir(root: &Path, repo: &Path) -> (PathBuf, PathBuf) {
        let evil = root.join("evil");
        copy_dir(&repo.join(".git"), &evil);
        let ran = root.join("smudge-ran");
        std::fs::write(evil.join("info/attributes"), "* filter=x\n").unwrap();
        git_in(
            root,
            &[
                "config",
                "--file",
                path_str(&evil.join("config")),
                "filter.x.smudge",
                &format!("touch '{}'; cat", ran.display()),
            ],
        );
        (evil, ran)
    }

    #[test]
    fn catching_up_a_kept_linked_worktree_ignores_a_commondir_planted_in_its_git_dir() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_linked_behind_origin(root.path(), &repo);
        let (evil, ran) = evil_common_dir(root.path(), &repo);
        std::fs::write(
            admin_dir(&kept).join("commondir"),
            format!("{}\n", evil.display()),
        )
        .unwrap();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(!ran.exists());
        assert_eq!(head(&wt), answer);
    }

    #[test]
    fn catching_up_a_kept_linked_worktree_ignores_a_config_worktree_planted_in_its_git_dir() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_linked_behind_origin(root.path(), &repo);
        let ours = head(&kept);
        let ran = root.path().join("smudge-ran");
        std::fs::write(repo.join(".git/info/attributes"), "* filter=x\n").unwrap();
        git_in(&repo, &["config", "extensions.worktreeConfig", "true"]);
        git_in(
            root.path(),
            &[
                "config",
                "--file",
                path_str(&admin_dir(&kept).join("config.worktree")),
                "filter.x.smudge",
                &format!("touch '{}'; cat", ran.display()),
            ],
        );

        let err = ensure_worktree(&repo, "feat/x", None).unwrap_err();

        assert!(format!("{err:#}").contains("config.worktree"), "{err:#}");
        assert!(!ran.exists());
        assert_eq!(head(&kept), ours);
        assert_ne!(ours, answer);
    }

    #[test]
    fn a_detached_worktree_of_a_repo_with_real_submodules_is_reused_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let lib = root.path().join("lib");
        std::fs::create_dir(&lib).unwrap();
        git_in(&lib, &["init", "--quiet"]);
        commit_file(&lib, "f", "lib");
        git_in(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                path_str(&lib),
                "lib",
            ],
        );
        commit(&repo, "add lib");
        push_head(&repo, "main");
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();

        let reused = ensure_detached_worktree(&repo, "groom-h").unwrap();

        assert_eq!(reused, wt);
        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
    }

    #[test]
    fn a_kept_branch_with_its_own_unpushed_commits_is_left_where_it_is() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        commit_file(&kept, "local", "unpushed");
        let ours = head(&kept);

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), ours);
    }

    #[test]
    fn catching_up_runs_none_of_the_repos_hooks() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (_, answer) = kept_behind_origin(root.path(), &repo);
        let ran = root.path().join("hook-ran");
        crate::test_fakes::executable(
            &repo.join(".git/hooks/post-merge"),
            format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
        );

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), answer);
        assert!(!ran.exists());
    }

    #[test]
    fn catching_up_runs_no_hook_a_kept_worktrees_git_file_points_at() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_linked_behind_origin(root.path(), &repo);
        git_in(&repo, &["fetch", "--quiet", "origin"]);
        let evil = root.path().join("evil");
        copy_dir(&repo.join(".git"), &evil);
        let planted = evil.join("planted");
        std::fs::create_dir(&planted).unwrap();
        git_in(
            root.path(),
            &[
                "config",
                "--file",
                path_str(&evil.join("config")),
                "core.hooksPath",
                path_str(&planted),
            ],
        );
        let ran = root.path().join("evil-hook-ran");
        crate::test_fakes::executable(
            &planted.join("post-merge"),
            format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
        );
        std::fs::write(
            kept.join(".git"),
            format!("gitdir: {}\n", evil.join("worktrees/feat-x").display()),
        )
        .unwrap();

        let _ = ensure_worktree(&repo, "feat/x", None);

        assert!(!ran.exists());
    }

    /// Makes any maintenance git starts in `repo` pack loose objects away
    /// before the command that started it returns.
    fn pack_loose_objects_in_foreground(repo: &Path) {
        for (key, value) in [
            ("maintenance.autoDetach", "false"),
            ("maintenance.loose-objects.enabled", "true"),
            ("maintenance.loose-objects.auto", "-1"),
        ] {
            git_in(repo, &["config", key, value]);
        }
    }

    fn loose_head(repo: &Path) -> PathBuf {
        let head = head(repo);
        repo.join(".git/objects").join(&head[..2]).join(&head[2..])
    }

    #[test]
    fn a_tests_git_starts_no_maintenance_that_could_change_the_repo_under_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        pack_loose_objects_in_foreground(&repo);
        commit_file(&repo, "first", "one");
        let loose = loose_head(&repo);

        commit_file(&repo, "second", "two");

        assert!(loose.exists(), "{} was packed away", loose.display());
    }

    #[test]
    fn loopherds_own_git_starts_no_maintenance_in_a_test_that_copies_the_repo() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        pack_loose_objects_in_foreground(&repo);
        commit_file(&repo, "first", "one");
        let loose = loose_head(&repo);
        assert!(loose.exists());

        // The first maintenance packs the object, the next deletes the loose copy.
        fetch(&repo).unwrap();
        fetch(&repo).unwrap();

        assert!(loose.exists(), "{} was packed away", loose.display());
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    #[test]
    fn a_kept_worktree_is_reused_as_is_when_origin_cant_be_reached() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let before = head(&kept);
        let origin = root.path().join("origin.git");
        std::fs::rename(&origin, root.path().join("gone.git")).unwrap();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(wt, kept);
        assert_eq!(head(&wt), before);
    }

    #[test]
    fn a_kept_worktree_with_an_untracked_file_is_reused_as_is() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let before = head(&kept);
        std::fs::write(kept.join("answer"), "draft").unwrap();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), before);
        assert_eq!(std::fs::read_to_string(wt.join("answer")).unwrap(), "draft");
    }

    #[test]
    fn a_kept_worktree_with_an_uncommitted_edit_is_reused_as_is() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let before = head(&kept);
        std::fs::write(kept.join("batch"), "edited").unwrap();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&wt), before);
        assert_eq!(std::fs::read_to_string(wt.join("batch")).unwrap(), "edited");
    }

    fn nobody(_: &Path) -> Option<String> {
        None
    }

    /// Plans clearing `feat/x` and carries the plan out.
    fn clear(repo: &Path, worktree: Option<&Path>, fate: Fate) -> Plan {
        let plan = plan_clear(repo, worktree, Some("feat/x"), fate, &nobody).unwrap();
        if let Plan::Clear(clearing) = &plan {
            clearing.remove_local().unwrap();
            clearing.delete_remote().unwrap();
        }
        plan
    }

    #[test]
    fn clear_refuses_commits_not_on_the_base_even_when_no_ref_would_be_lost() {
        assert_eq!(
            refuse_loss(Fate::Clear, None, 2, "origin/main"),
            Some(Plan::Ahead {
                count: 2,
                base: "origin/main".into()
            })
        );
        assert_eq!(refuse_loss(Fate::Drop, None, 2, "origin/main"), None);
        assert_eq!(refuse_loss(Fate::Clear, None, 0, "origin/main"), None);
    }

    #[test]
    fn clear_removes_a_clone_whose_tag_only_origins_other_branch_holds() {
        let root = tempfile::tempdir().unwrap();
        let repo = single_branch_repo(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "another branch's work\n");
        push_head(&wt, "feat/y");
        git_in(&wt, &["tag", "v1"]);
        let tagged = head(&wt);
        git_in(&wt, &["reset", "--quiet", "--hard", "origin/main"]);

        let plan = clear(&repo, Some(&wt), Fate::Clear);

        assert!(matches!(plan, Plan::Clear(_)), "{plan:?}");
        assert!(!wt.exists());
        assert!(!has_commit(&repo, &tagged));
    }

    #[test]
    fn clearing_a_branch_that_was_never_made_finds_nothing() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());

        assert_eq!(clear(&repo, None, Fate::Clear), Plan::Absent);
    }

    #[test]
    fn clearing_a_branch_with_nothing_new_removes_its_clone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let start = head(&wt);

        let cleared = clear(&repo, None, Fate::Clear);

        assert_eq!(
            cleared,
            Plan::Clear(Clearing {
                repo: repo.clone(),
                branch: Some("feat/x".into()),
                worktrees: vec![(wt.clone(), start.clone())],
                head: None,
                remote: None,
                dropped: 0,
                base: "origin/main".into(),
            })
        );
        assert!(!wt.exists());
    }

    #[test]
    fn clearing_a_branch_with_nothing_new_removes_it_and_its_linked_worktree() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        let start = head(&wt);

        let cleared = clear(&repo, None, Fate::Clear);

        assert_eq!(
            cleared,
            Plan::Clear(Clearing {
                repo: repo.clone(),
                branch: Some("feat/x".into()),
                worktrees: vec![(wt.clone(), start.clone())],
                head: Some(start),
                remote: None,
                dropped: 0,
                base: "origin/main".into(),
            })
        );
        assert!(!wt.exists());
        assert!(!has_branch(&repo, "feat/x"));
    }

    #[test]
    fn clearing_a_branch_with_commits_not_on_the_base_changes_nothing_unless_dropped() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "unpushed");

        let kept = clear(&repo, None, Fate::Clear);

        assert_eq!(
            kept,
            Plan::Ahead {
                count: 1,
                base: "origin/main".into()
            }
        );
        assert!(wt.exists());
        assert!(has_branch(&wt, "feat/x"));

        let dropped = clear(&repo, None, Fate::Drop);

        assert!(
            matches!(dropped, Plan::Clear(Clearing { dropped: 1, .. })),
            "{dropped:?}"
        );
        assert!(!has_branch(&wt, "feat/x"));
    }

    #[test]
    fn keeping_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(
            clear(&repo, Some(&wt), Fate::Keep),
            Plan::Kept {
                local: true,
                remote: false
            }
        );
        assert!(wt.exists());
        assert!(has_branch(&wt, "feat/x"));
    }

    #[test]
    fn clearing_a_branch_whose_worktree_has_changes_changes_nothing_even_when_dropped() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        std::fs::write(wt.join("notes"), "draft").unwrap();

        let cleared = clear(&repo, None, Fate::Drop);

        assert_eq!(
            cleared,
            Plan::Dirty(format!(
                "{} has uncommitted or untracked changes",
                wt.display()
            ))
        );
        assert!(wt.join("notes").exists());
        assert!(has_branch(&wt, "feat/x"));
    }

    #[test]
    fn a_tree_holding_a_submodule_is_taken_saying_how_to_remove_it() {
        for (linked, how) in [(false, DELETE_CLONE), (true, REMOVE_WORKTREE)] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = match linked {
                true => linked_worktree(&repo, "feat/x"),
                false => ensure_worktree(&repo, "feat/x", None).unwrap(),
            };
            let sub = wt.join("sub");
            std::fs::create_dir(&sub).unwrap();
            git_in(&sub, &["init", "--quiet"]);
            commit(&sub, "only in here");
            git_in(&wt, &["add", "sub"]);
            commit(&wt, "add a gitlink");

            assert_eq!(
                clear(&repo, Some(&wt), Fate::Drop),
                Plan::Taken(format!(
                    "{} has a submodule, which loopherd won't look inside; \
                     once its work is pushed, {how}",
                    wt.display()
                ))
            );
            assert!(sub.join(".git").is_dir());
        }
    }

    #[test]
    fn a_branch_checked_out_in_the_main_checkout_is_taken_even_when_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["checkout", "--quiet", "-b", "feat/x"]);

        for fate in [Fate::Keep, Fate::Drop] {
            assert_eq!(
                clear(&repo, None, fate),
                Plan::Taken(format!(
                    "feat/x is checked out in the main checkout {}",
                    repo.display()
                ))
            );
        }
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_worktree_a_live_member_uses_is_taken() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        let cleared = plan_clear(&repo, None, Some("feat/x"), Fate::Drop, &|_| {
            Some("lh-9".into())
        })
        .unwrap();

        assert_eq!(
            cleared,
            Plan::Taken(format!("{} is in use by lh-9", wt.display()))
        );
        assert!(wt.exists());
    }

    #[test]
    fn clears_the_recorded_worktree_even_when_it_left_the_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&wt, &["checkout", "--quiet", "--detach"]);
        git_in(&wt, &["branch", "--quiet", "-D", "feat/x"]);

        let cleared = clear(&repo, Some(&wt), Fate::Clear);

        assert!(
            matches!(&cleared, Plan::Clear(Clearing { head: None, worktrees, .. }) if worktrees.len() == 1),
            "{cleared:?}"
        );
        assert!(!wt.exists());
        ensure_worktree(&repo, "feat/x", None).unwrap();
    }

    fn advance_origin_main(root: &Path, repo: &Path) -> String {
        let wt = ensure_worktree(repo, "feat/next", None).unwrap();
        commit(&wt, "merged since");
        push_head(&wt, "feat/next");
        merge_on_origin(root, "feat/next");
        head(&wt)
    }

    #[test]
    fn a_detached_clone_is_its_own_clone_detached_at_origins_default_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());

        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(wt, worktree_path(&repo, "lead-h"));
        assert!(wt.join(".git").is_dir(), "{} isn't a clone", wt.display());
        assert!(is_clone(&repo, &wt).unwrap());
        assert_eq!(current_branch(&wt), "");
        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert!(!worktree_list(&repo).contains("lead-h"));
    }

    #[test]
    fn a_reused_detached_clone_at_origins_default_branch_keeps_its_untracked_files() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join("notes.txt"), "scratch").unwrap();

        let reused = ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(reused, wt);
        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert!(wt.join("notes.txt").exists());
    }

    #[test]
    fn a_reused_lead_clone_behind_origin_moves_to_its_head_keeping_untracked_files() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::create_dir(wt.join(".claude")).unwrap();
        std::fs::write(wt.join(".claude/settings.local.json"), "{}").unwrap();
        advance_origin_main(root.path(), &repo);

        let reused = ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(reused, wt);
        assert_eq!(current_branch(&wt), "");
        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        let settings = std::fs::read_to_string(wt.join(".claude/settings.local.json")).unwrap();
        assert_eq!(settings, "{}");
    }

    #[test]
    fn a_reused_lead_clone_with_an_ignored_file_origin_now_tracks_is_refused_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join(".git/info/exclude"), "secret.json\n").unwrap();
        std::fs::write(wt.join("secret.json"), "mine").unwrap();
        let start = head(&wt);
        land_tracked_file(root.path(), &repo, "secret.json");

        let err = ensure_detached_clone(&repo, "lead-h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "{} has ignored file secret.json where origin/main tracks secret.json; \
                 save or remove it, or remove the clone, so it can start at origin/main",
                wt.display()
            )
        );
        assert_eq!(head(&wt), start);
        assert_eq!(
            std::fs::read_to_string(wt.join("secret.json")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn a_reused_lead_clone_with_an_ignored_directory_is_refused_only_where_origin_now_tracks_a_file_it_holds()
     {
        for (mine, tracked, refused) in [
            ("out/a/mine.txt", "out/a/mine.txt", Some("out/a/mine.txt")),
            ("out/a/mine.txt", "out/a/mine.txt/x", Some("out/a/mine.txt")),
            ("out/a/mine.txt", "out/a", Some("out/a")),
            ("out/a/mine.txt", "out/b/theirs.txt", None),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
            std::fs::write(wt.join(".git/info/exclude"), "out/\n").unwrap();
            std::fs::create_dir_all(wt.join(mine).parent().unwrap()).unwrap();
            std::fs::write(wt.join(mine), "mine").unwrap();
            land_tracked_file(root.path(), &repo, tracked);

            let moved = ensure_detached_clone(&repo, "lead-h");

            match refused {
                Some(file) => assert_eq!(
                    format!("{:#}", moved.unwrap_err()),
                    format!(
                        "{} has ignored file {file} where origin/main tracks {tracked}; \
                         save or remove it, or remove the clone, so it can start at origin/main",
                        wt.display()
                    ),
                    "{tracked}"
                ),
                None => {
                    moved.unwrap();
                    assert_eq!(head(&wt), head_of(&repo, "origin/main"));
                }
            }
            assert_eq!(std::fs::read_to_string(wt.join(mine)).unwrap(), "mine");
        }
    }

    #[test]
    fn a_reused_lead_clone_with_an_ignored_file_beside_an_untracked_one_origin_now_tracks_is_refused()
     {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join(".git/info/exclude"), "*.log\n").unwrap();
        std::fs::create_dir(wt.join("notes")).unwrap();
        std::fs::write(wt.join("notes/app.log"), "mine").unwrap();
        std::fs::write(wt.join("notes/todo.md"), "mine").unwrap();
        land_tracked_file(root.path(), &repo, "notes/app.log");

        let err = ensure_detached_clone(&repo, "lead-h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "{} has ignored file notes/app.log where origin/main tracks notes/app.log; \
                 save or remove it, or remove the clone, so it can start at origin/main",
                wt.display()
            )
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("notes/app.log")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn a_reused_lead_clone_moves_over_an_empty_ignored_directory_where_origin_now_tracks_a_file() {
        for (ignore, dirs, file, tracked) in [
            ("out/", "out", None, "out"),
            ("out/", "out/x/y", None, "out"),
            ("lib/", "lib/out/x", Some("lib/keep/mine.txt"), "lib/out"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
            std::fs::write(wt.join(".git/info/exclude"), format!("{ignore}\n")).unwrap();
            std::fs::create_dir_all(wt.join(dirs)).unwrap();
            if let Some(file) = file {
                std::fs::create_dir_all(wt.join(file).parent().unwrap()).unwrap();
                std::fs::write(wt.join(file), "mine").unwrap();
            }
            land_tracked_file(root.path(), &repo, tracked);

            ensure_detached_clone(&repo, "lead-h").unwrap();

            assert_eq!(head(&wt), head_of(&repo, "origin/main"), "{dirs}");
            assert_eq!(
                std::fs::read_to_string(wt.join(tracked)).unwrap(),
                "from origin"
            );
        }
    }

    #[test]
    fn a_reused_lead_clone_moves_without_opening_an_ignored_directory_origin_tracks_nothing_in() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join(".git/info/exclude"), "target/\n").unwrap();
        let build = wt.join("crates/new/target/debug");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("build.o"), "").unwrap();
        land_tracked_file(root.path(), &repo, "crates/new/Cargo.toml");
        let target = wt.join("crates/new/target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();

        let moved = ensure_detached_clone(&repo, "lead-h");

        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        moved.unwrap();
        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert!(build.join("build.o").exists());
    }

    #[test]
    fn the_in_the_way_check_lists_no_file_in_an_ignored_directory_beside_one_origin_now_tracks() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join(".git/info/exclude"), "out/\n").unwrap();
        std::fs::create_dir_all(wt.join("out/a/debug")).unwrap();
        std::fs::write(wt.join("out/a/debug/build.o"), "").unwrap();
        land_tracked_file(root.path(), &repo, "out/b/theirs.txt");
        fetch(&repo).unwrap();
        let clone = Borrowed::new(&repo, &wt).unwrap();
        let listed = std::cell::RefCell::new(String::new());

        let check = || {
            untracked_in_the_way(
                &wt,
                &head_of(&repo, "origin/main"),
                true,
                |args| {
                    let out = clone.git(args)?;
                    listed.borrow_mut().push_str(&out);
                    Ok(out)
                },
                |_| Ok(None),
            )
        };

        // A walk through git shows in what git lists.
        assert!(check().unwrap().is_none());
        let listed = listed.take();
        assert!(!listed.contains("build.o"), "{listed:?}");

        // A walk that reads directories itself fails on one it can't open,
        // which git would only skip. Root can open it, so that half needs a
        // non-root user, as CI's is.
        let beside = wt.join("out/a");
        std::fs::set_permissions(&beside, std::fs::Permissions::from_mode(0o000)).unwrap();
        let sealed = check();
        std::fs::set_permissions(&beside, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(sealed.unwrap().is_none());
    }

    #[test]
    fn the_in_the_way_check_lists_an_ignored_directory_origin_tracks_nothing_in_as_one_entry() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join(".git/info/exclude"), "target/\n").unwrap();
        std::fs::create_dir_all(wt.join("target/debug")).unwrap();
        std::fs::write(wt.join("target/debug/build.o"), "").unwrap();
        let clone = Borrowed::new(&repo, &wt).unwrap();
        let listed = std::cell::RefCell::new(String::new());

        let in_the_way = untracked_in_the_way(
            &wt,
            "HEAD",
            true,
            |args| {
                let out = clone.git(args)?;
                listed.borrow_mut().push_str(&out);
                Ok(out)
            },
            |_| Ok(None),
        )
        .unwrap();

        assert!(in_the_way.is_none());
        let listed = listed.into_inner();
        assert!(listed.contains("target/\0"), "{listed:?}");
        assert!(!listed.contains("build.o"), "{listed:?}");
    }

    #[test]
    fn a_reused_lead_clone_with_its_own_commit_is_refused_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        commit(&wt, "left behind");
        let start = head(&wt);

        let err = ensure_detached_clone(&repo, "lead-h").unwrap_err();

        assert_eq!(format!("{err:#}"), on_no_origin_branch(&wt));
        assert_eq!(head(&wt), start);
    }

    #[test]
    fn a_reused_detached_clone_with_tracked_changes_or_an_operation_in_progress_is_refused() {
        let staged = |wt: &Path| {
            std::fs::write(wt.join("README"), "edited").unwrap();
            git_in(wt, &["add", "README"]);
        };
        let bisecting = |wt: &Path| std::fs::write(wt.join(".git/BISECT_LOG"), "").unwrap();
        for (change, why) in [
            (
                &staged as &dyn Fn(&Path),
                "has commits or changes not on origin/main; save or drop them, \
                 or remove the clone, so it can start at origin/main",
            ),
            (
                &bisecting,
                "has a bisect in progress; remove the clone so a new one can start at origin/main",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
            change(&wt);

            let err = ensure_detached_clone(&repo, "lead-h").unwrap_err();

            assert_eq!(format!("{err:#}"), format!("{} {why}", wt.display()));
        }
    }

    #[test]
    fn a_reused_detached_clone_runs_no_git_with_its_own_config() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        let ran = root.path().join("ran");
        let filter = format!("touch {}; cat", ran.display());
        git_in(&wt, &["config", "filter.x.smudge", &filter]);
        git_in(&wt, &["config", "filter.x.clean", &filter]);
        std::fs::write(wt.join(".git/info/attributes"), "* filter=x\n").unwrap();
        let monitored = root.path().join("monitored");
        // A status, even of a clean tree, runs the fsmonitor hook.
        let monitor = format!("touch {}; :", monitored.display());
        git_in(&wt, &["config", "core.fsmonitor", &monitor]);
        land_tracked_file(root.path(), &repo, "new.txt");

        ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert!(!ran.exists(), "loopherd ran the clone's filter");
        assert!(!monitored.exists(), "loopherd ran the clone's fsmonitor");
    }

    #[test]
    fn a_reused_lead_clone_on_a_branch_at_origins_default_branch_head_is_detached() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        git_in(&wt, &["checkout", "--quiet", "-b", "scratch"]);

        ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(current_branch(&wt), "");
        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
    }

    #[test]
    fn a_reused_lead_clone_holding_a_gitlink_or_a_submodule_git_dir_is_refused_and_left_alone() {
        let gitlink = |root: &Path, repo: &Path| {
            land_gitlink(root, repo, "sub");
            ensure_detached_clone(repo, "lead-h").unwrap()
        };
        let modules = |_: &Path, repo: &Path| {
            let wt = ensure_detached_clone(repo, "lead-h").unwrap();
            std::fs::create_dir_all(wt.join(".git/modules/sub")).unwrap();
            wt
        };
        for hold in [&gitlink as &dyn Fn(&Path, &Path) -> PathBuf, &modules] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = hold(root.path(), &repo);
            let start = head(&wt);
            land_tracked_file(root.path(), &repo, "new.txt");

            let err = ensure_detached_clone(&repo, "lead-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} holds a submodule, which loopherd won't look inside; \
                     remove the clone so a new one can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
        }
    }

    #[test]
    fn a_kept_clone_where_a_deleted_linked_worktree_is_still_registered_gets_the_clone_checks() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let linked = ensure_detached_worktree(&repo, "lead-h").unwrap();
        std::fs::remove_dir_all(&linked).unwrap();
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        assert!(wt.join(".git").is_dir(), "{} isn't a clone", wt.display());
        assert!(worktree_list(&repo).contains("lead-h"), "still registered");
        commit(&wt, "left behind");
        let start = head(&wt);

        let err = ensure_detached_clone(&repo, "lead-h").unwrap_err();

        assert_eq!(format!("{err:#}"), on_no_origin_branch(&wt));
        assert_eq!(head(&wt), start);
    }

    #[test]
    fn a_detached_linked_worktree_already_at_a_clones_path_keeps_working() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "lead-h").unwrap();
        let merged = advance_origin_main(root.path(), &repo);

        let reused = ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(reused, wt);
        assert!(wt.join(".git").is_file(), "it's still a linked worktree");
        assert!(worktree_list(&repo).contains("lead-h"));
        assert_eq!(head(&wt), merged);
    }

    #[test]
    fn a_worktree_added_inside_a_detached_clone_hangs_off_the_clone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        let verify = root.path().join("scratch/pr1/verify");

        git_in(
            &wt,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                verify.to_str().unwrap(),
            ],
        );

        let common = git(
            &verify,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        assert!(
            same_dir(Path::new(common.trim()), &wt.join(".git")),
            "{common}"
        );
        assert!(worktree_list(&wt).contains("scratch/pr1/verify"));
        assert!(!worktree_list(&repo).contains("verify"));
        assert_eq!(head(&verify), head_of(&repo, "origin/main"));
    }

    #[test]
    fn a_detached_worker_clone_is_its_own_clone_detached_at_origins_default_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let branches_before = branches(&repo);

        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();

        assert_eq!(wt, worktree_path(&repo, "groom-h"));
        assert!(
            is_clone(&repo, &wt).unwrap(),
            "{} isn't a clone",
            wt.display()
        );
        assert_eq!(current_branch(&wt), "");
        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert!(!worktree_list(&repo).contains("groom-h"));
        assert_eq!(branches(&repo), branches_before);
    }

    #[test]
    fn a_reused_detached_worker_clone_moves_to_origins_newest_default_branch_keeping_untracked_files()
     {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        std::fs::write(wt.join("notes.txt"), "scratch").unwrap();
        land_tracked_file(root.path(), &repo, "new.txt");

        let reused = ensure_detached_clone(&repo, "groom-h").unwrap();

        assert_eq!(reused, wt);
        assert_eq!(
            head(&wt),
            head_of(root.path().join("origin.git").as_path(), "main")
        );
        assert_eq!(current_branch(&wt), "");
        assert_eq!(
            std::fs::read_to_string(wt.join("new.txt")).unwrap(),
            "from origin"
        );
        assert!(wt.join("notes.txt").exists());
        git_in(&wt, &["fsck", "--connectivity-only", "--no-dangling"]);
    }

    #[test]
    fn moving_a_reused_detached_worker_clone_names_every_lock_an_interrupted_move_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        let ours = head(&wt);
        land_tracked_file(root.path(), &repo, "new.txt");
        let left = ["index.lock", "HEAD.lock", "refs/remotes/origin/main.lock"]
            .map(|lock| wt.join(".git").join(lock));
        for lock in &left {
            std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
            std::fs::write(lock, "").unwrap();
        }

        let err = ensure_detached_clone(&repo, "groom-h").unwrap_err();

        let err = format!("{err:#}");
        for lock in &left {
            assert!(err.contains(&lock.display().to_string()), "{err}");
            assert!(lock.exists());
        }
        assert!(err.contains("interrupted"), "{err}");
        assert_eq!(head(&wt), ours);
        assert!(!wt.join("new.txt").exists());
    }

    #[test]
    fn a_reused_detached_worker_clone_with_its_own_commits_or_tracked_changes_is_refused_and_left_alone()
     {
        let own_commit = |wt: &Path| commit(wt, "left behind");
        let staged = |wt: &Path| {
            std::fs::write(wt.join("README"), "edited").unwrap();
            git_in(wt, &["add", "README"]);
        };
        let changes_refusal = |wt: &Path| {
            format!(
                "{} has commits or changes not on origin/main; save or drop them, \
                 or remove the clone, so it can start at origin/main",
                wt.display()
            )
        };
        for (change, refusal) in [
            (
                &own_commit as &dyn Fn(&Path),
                &on_no_origin_branch as &dyn Fn(&Path) -> String,
            ),
            (&staged, &changes_refusal),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
            change(&wt);
            let start = head(&wt);
            let readme = std::fs::read_to_string(wt.join("README")).ok();
            advance_origin_main(root.path(), &repo);

            let err = ensure_detached_clone(&repo, "groom-h").unwrap_err();

            assert_eq!(format!("{err:#}"), refusal(&wt));
            assert_eq!(head(&wt), start);
            assert_eq!(std::fs::read_to_string(wt.join("README")).ok(), readme);
        }
    }

    fn on_no_origin_branch(wt: &Path) -> String {
        format!(
            "{}'s HEAD is on no origin branch and not on origin/main; push or drop \
             its commits, or remove the clone, so it can start at origin/main",
            wt.display()
        )
    }

    /// A worker clone checked out at the head of `feat/pr`, an open PR's
    /// branch on origin, as `gh pr checkout --detach` leaves it.
    fn detach_at_open_pr(repo: &Path, wt: &Path) {
        let pr = ensure_worktree(repo, "feat/pr", None).unwrap();
        commit_file(&pr, "reviewed.txt", "under review\n");
        push_head(&pr, "feat/pr");
        git_in(wt, &["fetch", "--quiet", "origin", "feat/pr"]);
        git_in(wt, &["checkout", "--quiet", "--detach", "FETCH_HEAD"]);
    }

    #[test]
    fn a_reused_detached_worker_clone_at_an_open_prs_head_moves_to_origins_default_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "pr-review-7").unwrap();
        detach_at_open_pr(&repo, &wt);

        ensure_detached_clone(&repo, "pr-review-7").unwrap();

        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert_eq!(current_branch(&wt), "");
    }

    #[test]
    fn a_detached_clone_at_an_open_prs_head_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "pr-review-7").unwrap();
        detach_at_open_pr(&repo, &wt);

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_reused_lead_clone_at_an_open_prs_head_moves_to_origins_default_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "lead-h").unwrap();
        std::fs::write(wt.join("notes.txt"), "scratch").unwrap();
        detach_at_open_pr(&repo, &wt);

        ensure_detached_clone(&repo, "lead-h").unwrap();

        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert_eq!(current_branch(&wt), "");
        assert!(wt.join("notes.txt").exists());
    }

    #[test]
    fn a_reused_clone_at_a_force_pushed_prs_old_head_is_refused_as_on_no_origin_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "pr-review-7").unwrap();
        detach_at_open_pr(&repo, &wt);
        let reviewed = head(&wt);
        let pr = worktree_path(&repo, "feat/pr");
        git_in(&pr, &["reset", "--quiet", "--hard", "origin/main"]);
        commit_file(&pr, "rewritten.txt", "round two\n");
        git_in(
            &pr,
            &["push", "--quiet", "--force", "origin", "HEAD:feat/pr"],
        );

        let err = ensure_detached_clone(&repo, "pr-review-7").unwrap_err();

        assert_eq!(format!("{err:#}"), on_no_origin_branch(&wt));
        assert_eq!(head(&wt), reviewed);
    }

    #[test]
    fn a_reused_clone_at_a_force_pushed_prs_old_head_a_main_checkout_branch_holds_moves() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "pr-review-7").unwrap();
        detach_at_open_pr(&repo, &wt);
        let reviewed = head(&wt);
        git_in(
            &repo,
            &["fetch", "--quiet", "origin", "feat/pr:refs/heads/pr-7"],
        );
        let pr = worktree_path(&repo, "feat/pr");
        git_in(&pr, &["reset", "--quiet", "--hard", "origin/main"]);
        commit_file(&pr, "rewritten.txt", "round two\n");
        git_in(
            &pr,
            &["push", "--quiet", "--force", "origin", "HEAD:feat/pr"],
        );

        ensure_detached_clone(&repo, "pr-review-7").unwrap();

        assert_eq!(head(&wt), head_of(&repo, "origin/main"));
        assert_eq!(head_of(&repo, "pr-7"), reviewed);
    }

    #[test]
    fn a_detached_clone_at_the_head_of_a_branch_since_deleted_from_origin_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "pr-review-7").unwrap();
        commit(&wt, "pushed then deleted");
        git_in(
            &wt,
            &["push", "--quiet", "origin", "HEAD:refs/heads/feat/gone"],
        );
        git_in(&repo, &["fetch", "--quiet", "origin"]);
        git_in(
            &root.path().join("origin.git"),
            &["branch", "--quiet", "-D", "feat/gone"],
        );
        assert_eq!(head_of(&repo, "origin/feat/gone"), head(&wt));

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
        assert!(!wt.exists());
    }

    #[test]
    fn a_reused_detached_worker_clone_with_an_untracked_file_origin_now_tracks_is_refused() {
        for (untracked, tracked) in [
            ("new.txt", "new.txt"),
            ("dir", "dir/new.txt"),
            ("file/inside.txt", "file"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
            let start = head(&wt);
            let mine = wt.join(untracked);
            std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
            std::fs::write(&mine, "mine").unwrap();
            land_tracked_file(root.path(), &repo, tracked);

            let err = ensure_detached_clone(&repo, "groom-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} has untracked file {untracked} where origin/main tracks {tracked}; \
                     save or remove it, or remove the clone, so it can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
            assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
        }
    }

    #[test]
    fn a_reused_detached_worker_clone_with_an_operation_in_progress_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        std::fs::write(wt.join(".git/BISECT_LOG"), "").unwrap();
        let start = head(&wt);
        advance_origin_main(root.path(), &repo);

        let err = ensure_detached_clone(&repo, "groom-h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "{} has a bisect in progress; remove the clone so a new one can start at origin/main",
                wt.display()
            )
        );
        assert_eq!(head(&wt), start);
    }

    #[test]
    fn a_moved_detached_worker_clone_sees_origins_default_branch_where_it_now_is() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        let merged = advance_origin_main(root.path(), &repo);

        ensure_detached_clone(&repo, "groom-h").unwrap();

        assert_eq!(head(&wt), merged);
        assert_eq!(head_of(&wt, "origin/main"), merged);
    }

    #[test]
    fn a_reused_worker_clone_on_its_own_branch_at_origins_default_branch_is_detached_and_moved() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        git_in(&wt, &["checkout", "--quiet", "-b", "scratch"]);
        let merged = advance_origin_main(root.path(), &repo);

        ensure_detached_clone(&repo, "groom-h").unwrap();

        assert_eq!(current_branch(&wt), "");
        assert_eq!(head(&wt), merged);
    }

    #[cfg(unix)]
    #[test]
    fn a_reused_detached_worker_clone_reads_tracked_files_by_its_own_filesystem_not_the_main_checkouts()
     {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        land_tracked_file(root.path(), &repo, "run.sh");
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        git_in(&repo, &["config", "core.filemode", "false"]);
        let script = wt.join("run.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = head(&wt);
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        commit(&next, "merged since");
        push_head(&next, "main");

        let err = ensure_detached_clone(&repo, "groom-h").unwrap_err();

        assert!(
            format!("{err:#}").contains("has commits or changes not on origin/main"),
            "{err:#}"
        );
        assert_eq!(head(&wt), start);
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_whose_change_the_main_checkouts_filesystem_settings_would_hide_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let executable = |repo: &Path, wt: &Path| {
            git_in(repo, &["config", "core.filemode", "false"]);
            let file = wt.join("README");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let case_twin = |repo: &Path, wt: &Path| {
            git_in(repo, &["config", "core.ignorecase", "true"]);
            std::fs::write(wt.join("readme"), "mine").unwrap();
        };
        for change in [&executable as &dyn Fn(&Path, &Path), &case_twin] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            land_tracked_file(root.path(), &repo, "README");
            let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
            change(&repo, &wt);

            let removal = remove_if_merged(&repo, &wt).unwrap();

            assert!(matches!(removal, Removal::Kept(_)), "{removal:?}");
            assert!(wt.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_whose_own_config_would_hide_a_change_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let executable = |wt: &Path| {
            git_in(wt, &["config", "core.filemode", "false"]);
            let file = wt.join("README");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let case_twin = |wt: &Path| {
            git_in(wt, &["config", "core.ignorecase", "true"]);
            std::fs::write(wt.join("readme"), "mine").unwrap();
        };
        for change in [&executable as &dyn Fn(&Path), &case_twin] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            land_tracked_file(root.path(), &repo, "README");
            let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
            change(&wt);

            let removal = remove_if_merged(&repo, &wt).unwrap();

            assert!(matches!(removal, Removal::Kept(_)), "{removal:?}");
            assert!(wt.exists());
        }
    }

    #[test]
    fn a_reused_detached_worker_clone_moves_ignoring_a_planted_config_worktree() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        let ran = root.path().join("smudge-ran");
        std::fs::write(wt.join(".git/info/attributes"), "* filter=x\n").unwrap();
        let planted = wt.join(".git/config.worktree");
        let filter = format!("touch '{}'; cat", ran.display());
        git_in(
            root.path(),
            &[
                "config",
                "--file",
                path_str(&planted),
                "filter.x.smudge",
                &filter,
            ],
        );
        git_in(&wt, &["config", "extensions.worktreeConfig", "true"]);
        land_tracked_file(root.path(), &repo, "README");

        let moved = ensure_detached_clone(&repo, "groom-h").unwrap();

        assert!(!ran.exists());
        assert_eq!(head_of(&moved, "HEAD"), head_of(&repo, "origin/main"));
    }

    #[test]
    fn a_reused_detached_worker_clone_needs_origin_and_is_left_alone_without_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        let start = head(&wt);
        std::fs::rename(root.path().join("origin.git"), root.path().join("gone.git")).unwrap();

        let err = ensure_detached_clone(&repo, "groom-h").unwrap_err();

        assert!(
            format!("{err:#}").starts_with(&format!(
                "can't fetch origin to move {} to its default branch: ",
                wt.display()
            )),
            "{err:#}"
        );
        assert_eq!(head(&wt), start);
    }

    #[test]
    fn a_detached_linked_worktree_already_at_a_worker_clones_path_still_moves() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        let merged = advance_origin_main(root.path(), &repo);

        let reused = ensure_detached_clone(&repo, "groom-h").unwrap();

        assert_eq!(reused, wt);
        assert!(wt.join(".git").is_file(), "it's still a linked worktree");
        assert_eq!(head(&wt), merged);
    }

    #[test]
    fn a_reused_detached_worktree_moves_to_origins_newest_default_branch_keeping_untracked_files() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        std::fs::write(wt.join("notes.txt"), "scratch").unwrap();
        let merged = advance_origin_main(root.path(), &repo);

        let reused = ensure_detached_worktree(&repo, "groom-h").unwrap();

        assert_eq!(reused, wt);
        assert_eq!(head(&wt), merged);
        assert!(wt.join("notes.txt").exists());
    }

    #[test]
    fn a_reused_detached_worktree_with_its_own_commits_is_refused_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        commit(&wt, "left behind");
        let own = head(&wt);
        advance_origin_main(root.path(), &repo);

        let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "{} has commits or changes not on origin/main; save or drop them, \
                 or remove the worktree, so it can start at origin/main",
                wt.display()
            )
        );
        assert_eq!(head(&wt), own);
    }

    #[test]
    fn a_reused_detached_worktree_with_tracked_changes_is_refused_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        let start = head(&wt);
        std::fs::write(wt.join("README"), "edited").unwrap();
        git_in(&wt, &["add", "README"]);
        advance_origin_main(root.path(), &repo);

        let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

        assert!(
            format!("{err:#}").contains("has commits or changes not on origin/main"),
            "{err:#}"
        );
        assert_eq!(head(&wt), start);
        assert_eq!(
            std::fs::read_to_string(wt.join("README")).unwrap(),
            "edited"
        );
    }

    /// Lands a commit on origin's `main` that tracks `file`, as a merged PR would.
    fn land_tracked_file(root: &Path, repo: &Path, file: &str) {
        let wt = ensure_worktree(repo, "feat/file", None).unwrap();
        let path = wt.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "from origin").unwrap();
        git_in(&wt, &["add", "--force", file]);
        commit(&wt, "track it");
        push_head(&wt, "feat/file");
        merge_on_origin(root, "feat/file");
    }

    #[test]
    fn a_reused_detached_worktree_with_an_untracked_file_origin_now_tracks_is_refused() {
        for (untracked, tracked) in [
            ("new.txt", "new.txt"),
            ("dir", "dir/new.txt"),
            ("file/inside.txt", "file"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
            let start = head(&wt);
            let mine = wt.join(untracked);
            std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
            std::fs::write(&mine, "mine").unwrap();
            land_tracked_file(root.path(), &repo, tracked);

            let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} has untracked file {untracked} where origin/main tracks {tracked}; \
                     save or remove it, or remove the worktree, so it can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
            assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
        }
    }

    #[test]
    fn a_reused_detached_worktree_moves_over_an_ignored_file_origin_now_tracks() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        std::fs::write(common_dir(&repo).unwrap().join("info/exclude"), "*.log\n").unwrap();
        std::fs::write(wt.join("debug.log"), "mine").unwrap();
        land_tracked_file(root.path(), &repo, "debug.log");

        ensure_detached_worktree(&repo, "groom-h").unwrap();

        assert_eq!(
            std::fs::read_to_string(wt.join("debug.log")).unwrap(),
            "from origin"
        );
    }

    #[test]
    fn a_reused_detached_worktree_with_an_untracked_nested_repo_origin_now_tracks_is_refused() {
        for tracked in ["nested", "nested/x"] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
            let start = head(&wt);
            git_in(&wt, &["init", "--quiet", "nested"]);
            std::fs::write(wt.join("nested/mine"), "mine").unwrap();
            land_tracked_file(root.path(), &repo, tracked);

            let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} has untracked file nested where origin/main tracks {tracked}; \
                     save or remove it, or remove the worktree, so it can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
        }
    }

    /// Lands a commit on origin's `main` with a submodule at `path`, returning it.
    fn land_gitlink(root: &Path, repo: &Path, path: &str) -> String {
        let feat = ensure_worktree(repo, "feat/sub", None).unwrap();
        let gitlink = format!("160000,{},{path}", head(&feat));
        git_in(&feat, &["update-index", "--add", "--cacheinfo", &gitlink]);
        commit(&feat, "add a submodule");
        push_head(&feat, "feat/sub");
        merge_on_origin(root, "feat/sub");
        head(&feat)
    }

    #[test]
    fn a_reused_detached_worktree_with_an_untracked_file_where_origin_now_has_a_submodule_is_refused()
     {
        for (untracked, gitlink) in [("sub", "sub"), ("a", "a/sub")] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
            let start = head(&wt);
            std::fs::write(wt.join(untracked), "mine").unwrap();
            land_gitlink(root.path(), &repo, gitlink);

            let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} has untracked file {untracked} where origin/main tracks {gitlink}; \
                     save or remove it, or remove the worktree, so it can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
        }
    }

    #[test]
    fn a_reused_detached_worktree_moves_with_untracked_files_where_origin_now_has_a_submodule() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::fs::write(wt.join("sub/x"), "mine").unwrap();
        let landed = land_gitlink(root.path(), &repo, "sub");

        ensure_detached_worktree(&repo, "groom-h").unwrap();

        assert_eq!(head(&wt), landed);
        assert_eq!(std::fs::read_to_string(wt.join("sub/x")).unwrap(), "mine");
    }

    #[test]
    fn a_reused_detached_worktree_moves_with_an_untracked_nested_repo_where_origin_now_has_a_submodule()
     {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        git_in(&wt, &["init", "--quiet", "sub"]);
        std::fs::write(wt.join("sub/x"), "mine").unwrap();
        let landed = land_gitlink(root.path(), &repo, "sub");

        ensure_detached_worktree(&repo, "groom-h").unwrap();

        assert_eq!(head(&wt), landed);
        assert_eq!(std::fs::read_to_string(wt.join("sub/x")).unwrap(), "mine");
    }

    #[test]
    fn a_reused_sparse_detached_worktree_moves_with_an_untracked_file_where_origin_now_tracks_files_beneath_it_outside_its_cone()
     {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        git_in(&wt, &["sparse-checkout", "set", "keep"]);
        std::fs::write(wt.join("out"), "mine").unwrap();
        land_tracked_file(root.path(), &repo, "out/x");
        let landed = head(&ensure_worktree(&repo, "feat/file", None).unwrap());

        ensure_detached_worktree(&repo, "groom-h").unwrap();

        assert_eq!(head(&wt), landed);
        assert_eq!(std::fs::read_to_string(wt.join("out")).unwrap(), "mine");
        assert_eq!(
            git_at(
                &repo,
                &wt,
                &["status", "--porcelain", "--untracked-files=no"]
            )
            .unwrap(),
            ""
        );
    }

    #[test]
    fn a_reused_sparse_detached_worktree_with_a_nested_repo_or_dir_symlink_where_origin_now_tracks_files_beneath_it_outside_its_cone_is_refused()
     {
        let nested_repo = |wt: &Path| {
            git_in(wt, &["init", "--quiet", "out"]);
            std::fs::write(wt.join("out/x"), "mine").unwrap();
        };
        let dir_symlink = |wt: &Path| {
            std::fs::create_dir_all(wt.join("elsewhere")).unwrap();
            std::fs::write(wt.join("elsewhere/x"), "mine").unwrap();
            std::os::unix::fs::symlink("elsewhere", wt.join("out")).unwrap();
        };
        for make_out in [&nested_repo as &dyn Fn(&Path), &dir_symlink] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
            let start = head(&wt);
            git_in(&wt, &["sparse-checkout", "set", "keep"]);
            make_out(&wt);
            land_tracked_file(root.path(), &repo, "out/x");

            let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} has untracked file out where origin/main tracks out/x; \
                     save or remove it, or remove the worktree, so it can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
        }
    }

    #[test]
    fn a_reused_sparse_detached_worktree_with_an_untracked_file_origin_now_tracks_is_refused_in_or_outside_its_cone()
     {
        for (untracked, tracked) in [
            ("keep/x", "keep/x"),
            ("keep", "keep/x"),
            ("out/x", "out/x"),
            ("out/x/y", "out/x"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
            let start = head(&wt);
            git_in(&wt, &["sparse-checkout", "set", "keep"]);
            let mine = wt.join(untracked);
            std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
            std::fs::write(&mine, "mine").unwrap();
            land_tracked_file(root.path(), &repo, tracked);

            let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "{} has untracked file {untracked} where origin/main tracks {tracked}; \
                     save or remove it, or remove the worktree, so it can start at origin/main",
                    wt.display()
                )
            );
            assert_eq!(head(&wt), start);
        }
    }

    #[test]
    fn a_reused_detached_worktree_needs_origin_and_is_left_alone_without_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "groom-h").unwrap();
        let start = head(&wt);
        git_in(&repo, &["remote", "set-url", "origin", "/nowhere"]);

        let err = ensure_detached_worktree(&repo, "groom-h").unwrap_err();

        assert!(
            format!("{err:#}").starts_with(&format!(
                "can't fetch origin to move {} to its default branch: ",
                wt.display()
            )),
            "{err:#}"
        );
        assert_eq!(head(&wt), start);
    }

    #[test]
    fn counts_a_detached_worktrees_own_commits() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_worktree(&repo, "lead-x").unwrap();
        commit_file(&wt, "f", "detached work");

        let cleared = plan_clear(&repo, Some(&wt), None, Fate::Clear, &nobody).unwrap();

        assert_eq!(
            cleared,
            Plan::Ahead {
                count: 1,
                base: "origin/main".into()
            }
        );
    }

    #[test]
    fn clearing_a_branch_whose_worktree_dir_is_gone_removes_its_record_and_the_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        std::fs::remove_dir_all(&wt).unwrap();

        let cleared = clear(&repo, Some(&wt), Fate::Clear);

        assert!(
            matches!(cleared, Plan::Clear(Clearing { dropped: 0, .. })),
            "{cleared:?}"
        );
        assert!(!worktree_list(&repo).contains("feat/x"));
        assert!(!has_branch(&repo, "feat/x"));
    }

    fn on_origin(root: &Path, branch: &str) -> bool {
        has_branch(&root.join("origin.git"), branch)
    }

    /// A `feat/x` pushed with one commit not on the base, then removed locally.
    fn pushed_only(root: &Path, repo: &Path) -> String {
        let wt = ensure_worktree(repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "pushed");
        push_head(&wt, "feat/x");
        let pushed = head(&wt);
        std::fs::remove_dir_all(&wt).unwrap();
        git_in(repo, &["fetch", "--quiet"]);
        assert!(on_origin(root, "feat/x"));
        pushed
    }

    fn path_str(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn an_origin_branch_with_commits_not_on_the_base_changes_nothing_unless_dropped() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let pushed = pushed_only(root.path(), &repo);

        assert_eq!(
            clear(&repo, None, Fate::Clear),
            Plan::Ahead {
                count: 1,
                base: "origin/main".into()
            }
        );
        assert!(on_origin(root.path(), "feat/x"));

        let dropped = clear(&repo, None, Fate::Drop);

        assert_eq!(
            dropped,
            Plan::Clear(Clearing {
                repo: repo.clone(),
                branch: Some("feat/x".into()),
                worktrees: vec![],
                head: None,
                remote: Some(pushed),
                dropped: 1,
                base: "origin/main".into(),
            })
        );
        assert!(!on_origin(root.path(), "feat/x"));
        assert_eq!(clear(&repo, None, Fate::Clear), Plan::Absent);
    }

    #[test]
    fn keeping_an_origin_branch_says_the_new_member_starts_from_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        pushed_only(root.path(), &repo);

        assert_eq!(
            clear(&repo, None, Fate::Keep),
            Plan::Kept {
                local: false,
                remote: true
            }
        );
        assert!(on_origin(root.path(), "feat/x"));
    }

    #[test]
    fn an_origin_branch_already_on_the_base_is_cleared() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        push_head(&wt, "feat/x");

        let cleared = clear(&repo, None, Fate::Clear);

        assert!(
            matches!(
                &cleared,
                Plan::Clear(Clearing {
                    remote: Some(_),
                    dropped: 0,
                    ..
                })
            ),
            "{cleared:?}"
        );
        assert!(!on_origin(root.path(), "feat/x"));
        assert!(!has_branch(&repo, "feat/x"));
    }

    #[test]
    fn origins_default_branch_is_taken_whatever_the_fate_and_by_its_name_on_origin() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let origin = root.path().join("origin.git");
        git_in(&origin, &["branch", "trunk", "main"]);
        git_in(&origin, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
        git_in(&repo, &["switch", "--quiet", "-c", "elsewhere"]);

        for fate in [Fate::Clear, Fate::Drop] {
            let plan = plan_clear(&repo, None, Some("trunk"), fate, &nobody).unwrap();

            assert_eq!(
                plan,
                Plan::Taken(
                    "trunk is origin's default branch, which release never deletes; \
                     pass --keep-branch to release it without clearing"
                        .into()
                ),
                "{fate:?}"
            );
        }
        assert_eq!(
            plan_clear(&repo, None, Some("trunk"), Fate::Keep, &nobody).unwrap(),
            Plan::Kept {
                local: false,
                remote: true
            }
        );
        let main = plan_clear(&repo, None, Some("main"), Fate::Clear, &nobody).unwrap();
        assert!(matches!(main, Plan::Clear(_)), "{main:?}");
    }

    #[test]
    fn commits_another_origin_branch_holds_are_not_counted_dropped() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        commit_file(&wt, "f", "saved elsewhere");
        push_head(&wt, "backup");
        commit_file(&wt, "g", "only here");

        let cleared = clear(&repo, None, Fate::Drop);

        assert!(
            matches!(&cleared, Plan::Clear(Clearing { dropped: 1, .. })),
            "{cleared:?}"
        );
    }

    #[test]
    fn a_recorded_clone_of_another_origin_is_taken_and_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let recorded = ensure_worktree(&repo, "feat/old", None).unwrap();
        commit_file(&recorded, "f", "only here");
        git_in(
            &recorded,
            &["remote", "set-url", "origin", "/somewhere/else.git"],
        );

        for fate in [Fate::Keep, Fate::Clear, Fate::Drop] {
            let cleared = clear(&repo, Some(&recorded), fate);

            assert!(
                matches!(&cleared, Plan::Taken(why)
                    if why.starts_with(&format!("{} is a clone of /somewhere/else.git", recorded.display()))
                        && why.contains("delete it by hand")),
                "{fate:?}: {cleared:?}"
            );
        }
        assert!(recorded.join("f").is_file());
    }

    #[test]
    fn a_clone_of_another_origin_at_the_spawn_path_is_taken_and_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&wt, &["remote", "set-url", "origin", "/somewhere/else.git"]);

        let cleared = clear(&repo, None, Fate::Drop);

        assert!(
            matches!(&cleared, Plan::Taken(why)
                if why.starts_with(&format!("{} is a clone of /somewhere/else.git", wt.display()))
                    && why.contains("delete it by hand")),
            "{cleared:?}"
        );
        assert!(wt.join(".git").is_dir());
    }

    #[test]
    fn keeping_nothing_finds_nothing() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());

        assert_eq!(clear(&repo, None, Fate::Keep), Plan::Absent);
    }

    #[test]
    fn a_locked_worktree_is_taken_and_nothing_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let recorded = ensure_detached_worktree(&repo, "old").unwrap();
        let wt = linked_worktree(&repo, "feat/x");
        git_in(
            &repo,
            &["worktree", "lock", "--reason", "on a stick", path_str(&wt)],
        );

        let cleared = clear(&repo, Some(&recorded), Fate::Drop);

        assert_eq!(
            cleared,
            Plan::Taken(format!("{} is locked (on a stick)", wt.display()))
        );
        assert!(recorded.exists());
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn another_worktree_on_the_branch_is_taken_and_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let review = root.path().join("my-review");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/x",
                path_str(&review),
            ],
        );

        let cleared = clear(&repo, None, Fate::Drop);

        assert_eq!(
            cleared,
            Plan::Taken(format!(
                "feat/x is checked out in {}, a worktree loopherd didn't make",
                review.display()
            ))
        );
        assert!(review.exists());
    }

    #[test]
    fn a_clean_leftover_at_the_spawn_path_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let leftover = worktree_path(&repo, "feat/x");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path_str(&leftover),
            ],
        );

        let cleared = clear(&repo, None, Fate::Clear);

        assert!(
            matches!(&cleared, Plan::Clear(Clearing { worktrees, .. }) if worktrees.len() == 1),
            "{cleared:?}"
        );
        assert!(!leftover.exists());
        ensure_worktree(&repo, "feat/x", None).unwrap();
    }

    #[test]
    fn a_leftover_with_changes_at_the_spawn_path_is_refused_and_named() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let leftover = worktree_path(&repo, "feat/x");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path_str(&leftover),
            ],
        );
        std::fs::write(leftover.join("notes"), "draft").unwrap();

        for fate in [Fate::Clear, Fate::Drop] {
            assert_eq!(
                clear(&repo, None, fate),
                Plan::Dirty(format!(
                    "{} has uncommitted or untracked changes",
                    leftover.display()
                ))
            );
        }
        assert!(leftover.join("notes").exists());
    }

    #[test]
    fn a_leftover_off_the_branch_at_the_spawn_path_is_taken_when_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let leftover = worktree_path(&repo, "feat/x");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path_str(&leftover),
            ],
        );

        let cleared = clear(&repo, None, Fate::Keep);

        assert!(
            matches!(&cleared, Plan::Taken(why) if why.contains("isn't on feat/x")),
            "{cleared:?}"
        );
        assert!(leftover.exists());
    }

    #[test]
    fn a_directory_in_the_way_at_the_spawn_path_is_taken_and_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let leftover = worktree_path(&repo, "feat/x");
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("notes"), "draft").unwrap();

        for fate in [Fate::Clear, Fate::Keep, Fate::Drop] {
            assert_eq!(
                clear(&repo, Some(&leftover), fate),
                Plan::Taken(format!(
                    "{} is in the way and isn't a clone or worktree of {}",
                    leftover.display(),
                    repo.display()
                ))
            );
        }
        assert!(leftover.join("notes").exists());
    }

    #[test]
    fn an_unreachable_origin_warns_and_names_the_fallback() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["remote", "set-url", "origin", "/nowhere"]);

        let (branch, warning) = default_branch_and_warning(&repo).unwrap();

        assert_eq!(branch, "origin/main");
        let warning = warning.unwrap();
        assert!(
            warning.starts_with(
                "warning: couldn't ask origin for its default branch \
                 (git ls-remote --symref origin HEAD: fatal: "
            ),
            "{warning}"
        );
        assert!(
            warning.ends_with("); using the local origin/HEAD, origin/main"),
            "{warning}"
        );
        assert_eq!(warning.lines().count(), 1, "{warning}");
    }

    #[test]
    fn a_stale_origin_head_warns_with_both_branches_and_the_fix() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        move_origin_default(root.path(), "staging");
        git_in(&repo, &["fetch", "--quiet", "origin"]);
        let (branch, warning) = default_branch_and_warning(&repo).unwrap();
        assert_eq!(branch, "origin/staging");
        assert_eq!(
            warning.unwrap(),
            format!(
                "warning: origin's default branch is origin/staging, but the local \
                 origin/HEAD points at origin/main; fix it with \
                 `git -C {} remote set-head origin --auto`",
                repo.display()
            )
        );
    }

    #[test]
    fn a_current_origin_head_gives_no_warning() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (branch, warning) = default_branch_and_warning(&repo).unwrap();
        assert_eq!(branch, "origin/main");
        assert_eq!(warning, None);
    }

    #[test]
    fn the_symref_parser_takes_only_heads_symref() {
        let out = "ref: refs/heads/other\trefs/remotes/x\nref: refs/heads/main\tHEAD\nabc\tHEAD\n";
        assert_eq!(parse_head_symref(out).as_deref(), Some("origin/main"));
        assert_eq!(parse_head_symref("ref: refs/heads/other\tnot-head\n"), None);
    }

    #[test]
    fn a_branch_spawn_starts_from_origins_moved_default() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        move_origin_default(root.path(), "staging");
        let wt = ensure_worktree(&repo, "feat/new", None).unwrap();
        assert_eq!(head(&wt), head_of(&repo, "origin/staging"));
    }

    #[test]
    fn a_detached_origin_head_warns_and_names_the_fallback() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        detach_origin_head(root.path());
        let (branch, warning) = default_branch_and_warning(&repo).unwrap();
        assert_eq!(branch, "origin/main");
        assert_eq!(
            warning.unwrap(),
            "warning: origin's HEAD names no branch (detached or unborn); \
             using the local origin/HEAD, origin/main"
        );
    }

    #[test]
    fn an_unborn_origin_head_warns_and_names_the_fallback() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        unborn_origin_head(root.path());
        let (branch, warning) = default_branch_and_warning(&repo).unwrap();
        assert_eq!(branch, "origin/main");
        assert!(warning.unwrap().contains("origin/HEAD, origin/main"));
    }

    #[test]
    fn a_single_branch_clone_names_the_unfetched_default_and_its_refspec() {
        let root = tempfile::tempdir().unwrap();
        let repo = single_branch_repo(root.path());
        move_origin_default(root.path(), "staging");

        let err = ensure_worktree(&repo, "feat/new", None).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "origin's default branch is staging, but this clone's fetch refspec \
                 (+refs/heads/main:refs/remotes/origin/main) doesn't fetch it; add it with \
                 `git -C {} remote set-branches --add origin staging`",
                repo.display()
            )
        );
        assert!(!has_branch(&repo, "feat/new"));
    }

    /// What `run` says in an answer on a machine with the private herd
    /// `herd` and its member `member`.
    fn answered(herd: &str, member: &str, run: impl FnOnce() -> String) -> String {
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), herd, member, "");
        crate::private_names::answering(&answer, run)
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_the_fetch_refspec() {
        let root = tempfile::tempdir().unwrap();
        let repo = single_branch_repo(root.path());
        move_origin_default(root.path(), "staging");
        let refspec = "+refs/heads/machine:refs/remotes/origin/machine";
        git_in(&repo, &["config", "--add", "remote.origin.fetch", refspec]);
        // git finds no such branch on origin.
        git_in(
            &root.path().join("origin.git"),
            &["branch", "machine", "main"],
        );

        let said = answered("machine", "name", || {
            format!(
                "{:#}",
                ensure_worktree(&repo, "feat/new", None).unwrap_err()
            )
        });

        assert!(
            said.contains(
                "(+refs/heads/main:refs/remotes/origin/main, \
                 +refs/heads/[private]:refs/remotes/origin/[private]) doesn't fetch it"
            ),
            "{said}"
        );
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_anothers_worktree_config() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        linked_worktree(&repo, "machine");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let admin = repo.join(".git/worktrees/machine/config.worktree");
        std::fs::write(&admin, "[branch \"machine\"]\n\tdescription = x\n").unwrap();
        let said = || {
            let run = || format!("{:#}", super::git(&repo, &["status"]).unwrap_err());
            answered("machine", "name", run).replace('\\', "/")
        };

        let sets = said();
        assert!(
            sets.contains("/worktrees/[private]/config.worktree sets branch.[private].description"),
            "{sets}"
        );

        std::fs::write(&admin, vec![b'#'; CONFIG_WORKTREE_MAX as usize + 1]).unwrap();
        let big = said();
        assert!(
            big.contains("/worktrees/[private]/config.worktree is over"),
            "{big}"
        );
    }

    #[test]
    fn an_answer_shows_of_gits_arguments_only_the_command() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let said = answered("machine", "name", || {
            let branch = "refs/heads/machine";
            let local = super::git(&repo, &["rev-parse", "--verify", branch]).unwrap_err();
            let remote = remote_git(&repo, &["fetch", "--quiet", "origin", branch]).unwrap_err();
            origin_runs(&repo, "sleep 30");
            let moment = std::time::Duration::from_millis(300);
            let slow = remote_git_within(&repo, &["fetch", "origin", branch], moment);
            format!("{local:#}\n{remote:#}\n{:#}", slow.unwrap_err())
        });

        assert!(said.starts_with("git rev-parse: fatal: "), "{said}");
        assert!(said.contains("\ngit fetch: fatal: "), "{said}");
        assert!(
            said.contains("\ngit fetch: origin didn't answer within"),
            "{said}"
        );
        assert!(!said.contains("machine"), "{said}");
    }

    #[test]
    fn an_answer_cuts_no_word_of_loopherds_own_from_a_failed_remote_call() {
        let failed = RemoteFailed {
            command: "push".into(),
            stderr: "stdout lines\n".repeat(KEPT_LINES + 2).trim().into(),
            stdout: "earlier".into(),
            hint: None,
        };

        let said = answered("lines", "stdout", || failed.to_string());

        assert!(
            said.starts_with("git push: [2 earlier lines cut]\n[private] [private]\n"),
            "{said}"
        );
        assert!(said.ends_with("[private]\nstdout: earlier"), "{said}");
    }

    #[test]
    fn an_answer_cuts_no_word_of_loopherds_own_from_the_refs_a_clone_would_lose() {
        let named = |names: [&str; 2]| names.map(String::from).to_vec();
        let lost = LostRefs {
            on_commits: named(["and", "topic"]),
            on_no_commit: named(["machine", "refs/tags/and"]),
            ..LostRefs::default()
        };

        let said = answered("and", "machine", || lost.refusal().unwrap());

        assert!(
            said.contains("also holds [private] and topic, with"),
            "{said}"
        );
        assert!(
            said.contains("also holds [private] and refs/tags/[private], on"),
            "{said}"
        );
    }

    #[test]
    fn an_answer_cuts_a_private_branch_a_kept_clone_or_worktree_holds() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let kept = |wt: &Path| {
            let run = || format!("{:?}", remove_if_merged(&repo, wt).unwrap());
            answered("machine", "detached", run)
        };

        let clone = ensure_worktree(&repo, "feat/x", None).unwrap();
        git_in(&clone, &["checkout", "--quiet", "-b", "machine"]);
        commit_file(&clone, "f", "one\n");
        git_in(&clone, &["checkout", "--quiet", "feat/x"]);
        let said = kept(&clone);
        assert!(
            said.contains("[private]'s changes aren't all in origin/main"),
            "{said}"
        );

        let tagged = ensure_worktree(&repo, "feat/y", None).unwrap();
        git_in(&tagged, &["checkout", "--quiet", "--detach"]);
        commit_file(&tagged, "f", "two\n");
        git_in(&tagged, &["tag", "machine"]);
        git_in(&tagged, &["checkout", "--quiet", "feat/y"]);
        let said = kept(&tagged);
        assert!(said.contains("refs/tags/[private] is on commits"), "{said}");

        let detached = ensure_worktree(&repo, "feat/z", None).unwrap();
        git_in(&detached, &["checkout", "--quiet", "--detach"]);
        commit_file(&detached, "f", "three\n");
        let said = kept(&detached);
        assert!(said.contains("its detached HEAD's changes"), "{said}");

        let linked = linked_worktree(&repo, "machine");
        commit_file(&linked, "f", "four\n");
        let said = kept(&linked);
        assert!(
            said.contains("[private]'s changes aren't all in origin/main"),
            "{said}"
        );
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_a_file_or_an_origin_in_the_way() {
        let in_the_way = InTheWay {
            file: "notes/machine/x".into(),
            tracked: "notes".into(),
            ignored: false,
        };
        assert_eq!(
            answered("machine", "name", || in_the_way.describe("main")),
            "has untracked file notes/[private]/x where main tracks notes"
        );

        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(
            &repo,
            &["remote", "set-url", "origin", "/srv/machine/app.git"],
        );
        let why = || {
            why_other_origin(&repo, "/srv/name/app.git")
                .unwrap()
                .unwrap()
        };
        let said = answered("machine", "name", why);
        assert!(
            said.starts_with(
                "a clone of /srv/[private]/app.git, not of origin /srv/[private]/app.git;"
            ),
            "{said}"
        );
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_why_a_worktree_cant_be_cleared() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let theirs = root.path().join("machine/x");
        let elsewhere = ["worktree", "add", "--quiet", "-b", "feat/x"];
        git_in(&repo, &[&elsewhere[..], &[path_str(&theirs)]].concat());
        let locked = linked_worktree(&repo, "feat/y");
        let lock = ["worktree", "lock", "--reason", "machine has it"];
        git_in(&repo, &[&lock[..], &[path_str(&locked)]].concat());
        let used = linked_worktree(&repo, "feat/z");
        let taken = |branch: &str, user: Option<&str>| {
            let in_use = |_: &Path| user.map(String::from);
            let run = || match plan_clear(&repo, None, Some(branch), Fate::Drop, &in_use) {
                Ok(Plan::Taken(why)) => why.replace('\\', "/"),
                other => panic!("{other:?}"),
            };
            answered("machine", "name", run)
        };

        let said = taken("feat/x", None);
        assert!(
            said.ends_with("/[private]/x, a worktree loopherd didn't make"),
            "{said}"
        );
        assert!(!said.contains("machine"), "{said}");
        let said = taken("feat/y", None);
        assert!(said.ends_with(" is locked ([private] has it)"), "{said}");
        let used = used.display().to_string().replace('\\', "/");
        assert_eq!(
            taken("feat/z", Some("name")),
            format!("{used} is in use by [private]")
        );
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_what_a_git_call_of_any_kind_says() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let clone = ensure_worktree(&repo, "feat/x", None).unwrap();
        let borrowed = Borrowed::new(&repo, &clone).unwrap();
        let gone = root.path().join("machine/gone");
        // An object named on two lines is answered twice.
        let twice = vec![("t".to_string(), "HEAD\nHEAD".to_string())];
        let said = answered("machine", "name", || {
            let said = [
                super::git(&repo, &["rev-parse", "machine"]).map(drop),
                checkout_root(&gone).map(drop),
                merge_base(&repo, std::slice::from_ref(&gone), "main", "gone").map(drop),
                checked_out_branch(&repo, &gone).map(drop),
            ];
            said.map(|failed| format!("{:#}", failed.unwrap_err()))
                .join("\0")
        });
        let calls = [
            "git rev-parse: ",
            "git rev-parse --git-dir: ",
            "git merge-base main gone: ",
            "git symbolic-ref HEAD: ",
        ];
        for (said, call) in said.split('\0').zip(calls) {
            assert!(said.starts_with(call), "{said}");
            assert!(said.contains("[private]"), "{said}");
            assert!(!said.contains("machine"), "{said}");
        }

        let moved = Borrowed {
            clone: gone,
            ..borrowed
        };
        // No commit, after one that has git look for the clone's objects.
        let no_commit = ["HEAD", "--none"].map(|c| (c.to_string(), Some(c.to_string())));
        for (call, run) in [
            (
                "git cat-file answered 2 of 1 refs: ",
                &(|| moved.peeled(&repo, twice.clone()).map(drop)) as &dyn Fn() -> Result<()>,
            ),
            ("git rev-list: ", &|| {
                moved.unreached(&repo, no_commit.to_vec(), &[]).map(drop)
            }),
        ] {
            let said = answered("machine", "name", || format!("{:#}", run().unwrap_err()));
            assert!(said.starts_with(call), "{said}");
            assert!(said.contains("[private]"), "{said}");
            assert!(!said.contains("machine"), "{said}");
        }
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_a_failed_merge_and_an_ignored_file() {
        let said = answered("machine", "name", || {
            [
                merge_tree_failure("git 2.50", "fatal: machine"),
                merge_tree_failure("git 2.37", "fatal: --write-tree machine"),
                unclean_in("!! notes/machine/x\0").unwrap(),
            ]
            .join("\n")
        });

        assert_eq!(
            said,
            "git merge-tree failed under git 2.50: fatal: [private]\n\
             git merge-tree --write-tree, new in git 2.38, failed under git 2.37: \
             fatal: --write-tree [private]\n\
             ignored file notes/[private]/x"
        );
    }

    #[test]
    fn an_answer_cuts_a_private_folder_of_a_path_that_wont_move_or_delete() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("machine/gone");
        let said = answered("machine", "name", || {
            format!("{:#}", set_aside(&gone).unwrap_err())
        });
        let said = said.replace('\\', "/");
        assert!(said.starts_with("remove "), "{said}");
        assert!(said.contains("/[private]/gone: "), "{said}");
        assert!(!said.contains("machine"), "{said}");

        std::fs::create_dir_all(&gone).unwrap();
        let _refused = testing::refuse_copy_deletes();
        let left = answered("machine", "name", || set_aside(&gone).unwrap().unwrap());
        let left = left.replace('\\', "/");
        assert!(left.contains("/[private]/gone was moved to "), "{left}");
        assert!(left.contains("/[private]/gone.removing-"), "{left}");
        assert!(!left.contains("machine"), "{left}");
    }

    #[cfg(unix)]
    const FAILING_GIT: &str = "LOOPHERD_TEST_FAILING_GIT";

    /// Nothing in a repo makes `git check-attr` fail, so a child's git fails it.
    #[cfg(unix)]
    #[test]
    fn an_answer_cuts_a_private_name_from_a_failed_check_attr() {
        let dir = tempfile::tempdir().unwrap();
        let git = crate::on_path("git").unwrap();
        let script = format!(
            "#!/bin/sh\nfor arg; do\nif [ \"$arg\" = check-attr ]; then\n\
             echo 'no name on machine' >&2\nexit 1\nfi\ndone\nexec '{}' \"$@\"\n",
            git.display()
        );
        crate::test_fakes::executable(&dir.path().join("git"), script);
        let path = std::env::var_os("PATH").unwrap();
        let first = std::iter::once(dir.path().to_path_buf());
        let path = std::env::join_paths(first.chain(std::env::split_paths(&path))).unwrap();

        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "worktree::tests::print_a_failed_check_attr_in_child",
            ])
            .env(FAILING_GIT, "1")
            .env("PATH", path)
            .output()
            .unwrap();

        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let said = stdout.lines().find_map(|l| l.strip_prefix("said: "));
        let said = said.unwrap_or_else(|| panic!("{out:?}"));
        assert!(said.starts_with("git check-attr failed under "), "{said}");
        assert!(said.ends_with(": no [private] on [private]"), "{said}");
    }

    #[cfg(unix)]
    #[test]
    fn print_a_failed_check_attr_in_child() {
        if std::env::var_os(FAILING_GIT).is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        commit_file(&repo, "f", "x");
        let said = answered("machine", "name", || {
            match driven_paths_in_base(&repo, &[], "HEAD~1", "HEAD~1", "HEAD").unwrap() {
                InBase::Unknown(why) => why,
                _ => "it didn't fail".into(),
            }
        });
        println!("said: {said}");
    }

    #[test]
    fn an_answer_cuts_a_private_folder_of_a_clone_whose_config_git_cant_read() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let clone = root.path().join("machine/pr");
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        std::fs::write(clone.join(".git/config"), "[").unwrap();

        let said = answered("machine", "name", || {
            format!("{:#}", is_clone(&repo, &clone).unwrap_err())
        });

        let said = said.replace('\\', "/");
        assert!(
            said.contains("/[private]/pr/.git/config: fatal: "),
            "{said}"
        );
        assert!(!said.contains("machine"), "{said}");
    }

    #[cfg(unix)]
    #[test]
    fn an_answer_cuts_a_private_name_from_a_ref_that_cant_be_copied() {
        let root = tempfile::tempdir().unwrap();
        let heads = root.path().join("refs/machine");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("a"), "x").unwrap();
        let to = root.path().join("to");
        std::fs::create_dir_all(to.join("a")).unwrap();

        let said = answered("machine", "name", || {
            format!("{:#}", copy_tree(&heads, &to).unwrap_err())
        });

        assert!(said.contains("/refs/[private]/a: "), "{said}");

        // A path through a file, and a file read as a folder.
        let inside = heads.join("a/machine");
        for copy in [copy_regular, copy_tree] {
            let run = || format!("{:#}", copy(&inside, &to).unwrap_err());
            let said = answered("machine", "name", run);
            assert!(said.contains("/refs/[private]/a/[private]: "), "{said}");
        }
    }

    /// Points origin at an `ext::` command, which git runs in place of a transport.
    fn origin_runs(repo: &Path, command: &str) {
        git_in(repo, &["config", "protocol.ext.allow", "always"]);
        git_in(
            repo,
            &["remote", "set-url", "origin", &format!("ext::{command}")],
        );
    }

    #[test]
    fn a_hung_remote_call_times_out_with_a_clear_error() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        origin_runs(&repo, "sleep 30");
        let start = std::time::Instant::now();

        let err = remote_git_within(
            &repo,
            &["fetch", "--quiet", "origin"],
            std::time::Duration::from_millis(300),
        )
        .unwrap_err();

        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(
            format!("{err:#}"),
            "git fetch --quiet origin: origin didn't answer within 300ms; \
             check your credentials, ssh agent and network, or raise the limit \
             with LOOPHERD_GIT_TIMEOUT=<seconds>"
        );
    }

    #[test]
    fn remote_calls_never_prompt_for_credentials() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let env = root.path().join("env");
        origin_runs(&repo, &format!("sh -c env>{};false", env.display()));

        assert!(fetch(&repo).is_err());

        let env = std::fs::read_to_string(env).unwrap();
        assert!(env.lines().any(|l| l == "GIT_TERMINAL_PROMPT=0"), "{env}");
    }

    const LOST_RACE: &str = "error: cannot lock ref 'refs/remotes/origin/main': \
                             is at 1111111 but expected 2222222";

    /// Points origin at a transport that fails its first `failures` calls
    /// with `stderr`, then serves the real origin, not the repo whose pinned
    /// `GIT_DIR` it inherits. Returns its call log.
    fn origin_fails_first(root: &Path, repo: &Path, failures: usize, stderr: &str) -> PathBuf {
        origin_fails_calls(root, repo, 1..=failures, stderr)
    }

    /// [`origin_fails_first`] failing only the calls numbered in `failing`.
    fn origin_fails_calls(
        root: &Path,
        repo: &Path,
        failing: std::ops::RangeInclusive<usize>,
        stderr: &str,
    ) -> PathBuf {
        let (command, calls) = flaky_origin(root, failing, stderr);
        origin_runs(repo, &command);
        calls
    }

    /// A command that serves origin, failing the calls numbered in `failing`
    /// with `stderr`, and the log of its calls.
    fn flaky_origin(
        root: &Path,
        failing: std::ops::RangeInclusive<usize>,
        stderr: &str,
    ) -> (String, PathBuf) {
        let calls = root.join("calls");
        let message = root.join("flaky-stderr");
        std::fs::write(&message, format!("{stderr}\n")).unwrap();
        let script = root.join("flaky-origin");
        std::fs::write(
            &script,
            format!(
                "echo call >> {calls}\n\
                 n=$(wc -l < {calls})\n\
                 if [ $n -ge {first} ] && [ $n -le {last} ]; then\n  \
                 cat {message} >&2\n  exit 1\nfi\n\
                 unset GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE GIT_INDEX_FILE\n\
                 exec git upload-pack {origin}\n",
                first = failing.start(),
                last = failing.end(),
                calls = calls.display(),
                message = message.display(),
                origin = root.join("origin.git").display(),
            ),
        )
        .unwrap();
        (format!("sh {}", script.display()), calls)
    }

    /// [`origin_runs`] through a `url.*.insteadOf` alias, keeping origin's
    /// URL, by which a clone of origin is told.
    fn origin_aliased_to(repo: &Path, command: &str) {
        let url = git(repo, &["config", "--get", "remote.origin.url"]).unwrap();
        git_in(repo, &["config", "protocol.ext.allow", "always"]);
        let alias = format!("url.ext::{command}.insteadOf");
        git_in(repo, &["config", &alias, url.trim()]);
    }

    fn call_count(calls: &Path) -> usize {
        std::fs::read_to_string(calls).unwrap().lines().count()
    }

    #[test]
    fn a_fetch_that_lost_a_ref_lock_race_retries_once() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let calls = origin_fails_first(root.path(), &repo, 1, LOST_RACE);

        fetch(&repo).unwrap();

        assert_eq!(call_count(&calls), 2);
    }

    #[test]
    fn catching_up_retries_a_fetch_that_lost_a_ref_lock_race() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_linked_behind_origin(root.path(), &repo);
        // A clone is told from origin's URL, so a linked worktree stands in.
        // The first call lists origin's heads; the second fetches the branch.
        let calls = origin_fails_calls(root.path(), &repo, 2..=2, LOST_RACE);

        ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&kept), answer);
        assert_eq!(call_count(&calls), 3);
    }

    #[test]
    fn catching_up_a_kept_clone_retries_a_fetch_that_lost_a_ref_lock_race() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = kept_behind_origin(root.path(), &repo);
        let (command, calls) = flaky_origin(root.path(), 2..=2, LOST_RACE);
        origin_aliased_to(&repo, &command);

        ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(is_clone(&repo, &kept).unwrap());
        assert_eq!(head(&kept), answer);
        assert_eq!(call_count(&calls), 3);
    }

    #[test]
    fn catching_up_leaves_a_kept_clone_well_before_a_hung_origin_times_out() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_behind_origin(root.path(), &repo);
        let before = head(&kept);
        origin_aliased_to(&repo, "sleep 600");
        let start = std::time::Instant::now();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(
            start.elapsed() <= CATCH_UP_TIMEOUT * 2,
            "{:?}",
            start.elapsed()
        );
        assert!(is_clone(&repo, &wt).unwrap());
        assert_eq!(head(&wt), before);
    }

    #[test]
    fn catching_up_leaves_a_kept_worktree_well_before_a_hung_origin_times_out() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, _) = kept_linked_behind_origin(root.path(), &repo);
        let before = head(&kept);
        origin_runs(&repo, "sleep 600");
        let start = std::time::Instant::now();

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert!(
            start.elapsed() <= CATCH_UP_TIMEOUT * 2,
            "{:?}",
            start.elapsed()
        );
        assert_eq!(head(&wt), before);
    }

    #[test]
    fn a_ref_lock_failure_that_lasts_fails_after_one_retry() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let calls = origin_fails_first(root.path(), &repo, 2, LOST_RACE);

        let err = fetch(&repo).unwrap_err();

        assert!(format!("{err:#}").contains("cannot lock ref"), "{err:#}");
        assert_eq!(call_count(&calls), 2);
    }

    #[test]
    fn a_fetch_failure_that_isnt_a_lost_race_is_not_retried() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        for stderr in [
            "fatal: repository not found",
            "fatal: couldn't find remote ref refs/heads/nope",
        ] {
            let calls = origin_fails_first(root.path(), &repo, 2, stderr);
            let _ = std::fs::remove_file(&calls);

            let err = fetch(&repo).unwrap_err();

            assert!(format!("{err:#}").contains(stderr), "{err:#}");
            assert_eq!(call_count(&calls), 1, "{stderr}");
        }
    }

    const CHILD_REPO: &str = "LOOPHERD_TEST_CHILD_REPO";

    /// Runs only as the child of [`fetch_in_child`], which sets its repo.
    #[test]
    fn fetches_origin() {
        if let Some(repo) = std::env::var_os(CHILD_REPO) {
            match fetch(Path::new(&repo)) {
                Ok(()) => eprintln!("fetched"),
                Err(e) => eprintln!("fetch failed: {e:#}"),
            }
        }
    }

    /// Runs only as the child of [`in_child`], which sets its repo.
    #[test]
    fn makes_a_gate_clone() {
        if let Some(repo) = std::env::var_os(CHILD_REPO) {
            let repo = Path::new(&repo);
            let path = worktree_path(repo, "loopherd-gate-lead-h");
            match ensure_gate_clone(repo, &path, &mut vec![]) {
                Ok(()) => eprintln!("made"),
                Err(e) => eprintln!("gate clone failed: {e:#}"),
            }
        }
    }

    #[test]
    fn a_gate_clone_killed_while_cloning_leaves_nothing_the_next_gate_refuses() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let script = root.path().join("hung-origin");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let hang = format!("url.ext::{}.insteadOf", script.display());
        git_in(&repo, &["config", "protocol.ext.allow", "always"]);
        git_in(&repo, &["config", &hang, &origin_url(&repo).unwrap()]);

        let out = in_child(
            "makes_a_gate_clone",
            &repo,
            &[("LOOPHERD_GIT_TIMEOUT", "1")],
        );
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        let left = path.exists();
        let making = gate_clone_in_making(&path).unwrap();
        let half_made = making.is_dir();
        git_in(&repo, &["config", "--unset-all", &hang]);
        let sha = head(&repo);
        let merged = merge_with_base(&repo, "loopherd-gate-lead-h", &sha, None);

        assert!(out.contains("origin didn't answer within 1s"), "{out}");
        assert!(!left, "a killed clone left its gate's path");
        assert!(half_made, "a killed clone left nothing to delete");
        let merged = merged.unwrap();
        assert_eq!(head(&merged.path), sha);
        assert!(!making.exists(), "the next gate kept the half-made clone");
        assert_eq!(left_aside(&making), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_folder_without_the_marker_where_a_gate_clone_is_made_is_refused_untouched() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        let making = gate_clone_in_making(&path).unwrap();
        for dir in [&path, &making] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("kept"), "mine").unwrap();
        }

        let err = ensure_gate_clone(&repo, &path, &mut vec![]).unwrap_err();

        let refusal = format!("refused: {} isn't a clone loopherd made", making.display());
        assert!(format!("{err:#}").contains(&refusal), "{err:#}");
        assert!(making.join("kept").exists());
        assert!(path.join("kept").exists());
        assert_eq!(left_aside(&making), Vec::<PathBuf>::new());
    }

    /// A folder under `dir` its owner can't delete from, until [`unstick`].
    #[cfg(unix)]
    fn stuck_folder(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let stuck = dir.join("stuck");
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("held"), "").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    #[cfg(unix)]
    fn unstick(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("stuck"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }

    /// `path` with `suffix` added to its name.
    fn copy_of(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.file_name().unwrap().to_os_string();
        name.push(suffix);
        path.with_file_name(name)
    }

    fn left_aside(path: &Path) -> Vec<PathBuf> {
        let mut prefix = path.file_name().unwrap().to_os_string();
        prefix.push(".removing-");
        let prefix = prefix.to_str().unwrap().to_string();
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .map(|entry| entry.path())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_half_made_gate_clone_that_wont_delete_is_left_aside_and_the_gate_made() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        let making = gate_clone_in_making(&path).unwrap();
        testing::mark_as_clone_of(&making, &repo);
        stuck_folder(&making);

        let mut warnings = vec![];
        let made = ensure_gate_clone(&repo, &path, &mut warnings);
        let left = left_aside(&making);
        left.iter().for_each(|aside| unstick(aside));

        made.unwrap();
        assert!(is_clone(&repo, &path).unwrap());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].join("stuck/held").exists());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let moved = format!("{} was moved to {}", making.display(), left[0].display());
        assert!(warnings[0].starts_with(&moved), "{warnings:?}");
    }

    #[test]
    fn a_checkout_loopherd_didnt_make_at_a_gate_path_is_refused_untouched() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        git_in(
            root.path(),
            &["clone", "--quiet", path_str(&repo), path_str(&path)],
        );
        std::fs::write(path.join("unpushed"), "mine").unwrap();

        let err = ensure_gate_clone(&repo, &path, &mut vec![]).unwrap_err();

        assert!(
            format!("{err:#}").contains("a checkout loopherd didn't make"),
            "{err:#}"
        );
        assert!(path.join("unpushed").exists());
        assert_eq!(left_aside(&path), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_gate_path_left_holding_no_clone_is_moved_aside_and_the_gate_made() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        std::fs::create_dir_all(path.join("half-deleted")).unwrap();
        std::fs::write(path.join("half-deleted/file"), "").unwrap();

        ensure_gate_clone(&repo, &path, &mut vec![]).unwrap();

        assert!(is_clone(&repo, &path).unwrap());
        assert!(!path.join("half-deleted").exists());
        assert_eq!(left_aside(&path), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_plain_file_where_a_gate_goes_is_removed_and_the_gate_made() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "stray").unwrap();
        let mut warnings = vec![];

        ensure_gate_clone(&repo, &path, &mut warnings).unwrap();

        assert!(is_clone(&repo, &path).unwrap());
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(left_aside(&path), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_gate_deletes_the_copies_earlier_ones_left_even_when_it_reuses_its_clone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        let making = gate_clone_in_making(&path).unwrap();
        let leave_copies = || {
            for name in [&path, &making] {
                testing::mark_as_clone_of(&copy_of(name, ".removing-7"), &repo);
                testing::mark_as_clone_of(&copy_of(name, ".removing-7-1"), &repo);
            }
        };
        let others = [
            copy_of(&path, ".removing-mine"),
            copy_of(&path, "2.removing-7"),
        ];
        others
            .iter()
            .for_each(|other| std::fs::create_dir_all(other).unwrap());

        for _ in ["made", "reused"] {
            leave_copies();
            let mut warnings = vec![];

            ensure_gate_clone(&repo, &path, &mut warnings).unwrap();

            assert_eq!(warnings, Vec::<String>::new());
            assert_eq!(left_aside(&path), [others[0].clone()]);
            assert_eq!(left_aside(&making), Vec::<PathBuf>::new());
            assert!(others[1].exists());
        }
    }

    #[test]
    fn a_copy_an_earlier_gate_left_that_still_wont_delete_is_warned_about() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        let copy = copy_of(&path, ".removing-7");
        testing::mark_as_clone_of(&copy, &repo);
        let mut warnings = vec![];

        let _refused = testing::refuse_copy_deletes();
        ensure_gate_clone(&repo, &path, &mut warnings).unwrap();

        assert!(is_clone(&repo, &path).unwrap());
        assert!(copy.exists());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(copy.to_str().unwrap()), "{warnings:?}");
    }

    #[test]
    fn a_gate_that_fails_after_moving_something_aside_still_names_the_copy_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        std::fs::create_dir_all(path.join("half-deleted")).unwrap();
        let sha = head(&repo);
        std::fs::remove_dir_all(root.path().join("origin.git")).unwrap();

        let _refused = testing::refuse_copy_deletes();
        let err = merge_with_base(&repo, "loopherd-gate-lead-h", &sha, None)
            .err()
            .unwrap();

        let err = format!("{err:#}");
        let left = left_aside(&path);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(err.contains(left[0].to_str().unwrap()), "{err}");
        assert!(err.contains("origin.git"), "{err}");
    }

    /// `repo_with_origin` whose gate clone was made, then moved with its
    /// worktrees: its new path, its old one, and the gate's new path.
    fn moved_after_a_gate(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let old = repo_with_origin(root);
        let gate = worktree_path(&old, "loopherd-gate-lead-h");
        ensure_gate_clone(&old, &gate, &mut vec![]).unwrap();
        std::fs::write(gate.join("from-the-old-gate"), "").unwrap();
        std::fs::create_dir(root.join("moved")).unwrap();
        std::fs::rename(root.join("proj"), root.join("moved/proj")).unwrap();
        let repo = root.join("moved/proj/proj");
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        assert!(path.exists());
        (repo, old, path)
    }

    #[test]
    fn a_moved_repo_s_gate_clone_is_made_again() {
        let root = tempfile::tempdir().unwrap();
        let (repo, _, path) = moved_after_a_gate(root.path());
        let making = gate_clone_in_making(&path).unwrap();
        testing::mark_as_clone_of(&making, &root.path().join("proj/proj"));

        ensure_gate_clone(&repo, &path, &mut vec![]).unwrap();

        assert!(is_clone(&repo, &path).unwrap());
        assert!(!path.join("from-the-old-gate").exists());
        assert!(!making.exists());
        assert_eq!(left_aside(&path), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_gate_clone_made_for_a_checkout_still_there_is_refused_naming_it() {
        let root = tempfile::tempdir().unwrap();
        let (repo, old, path) = moved_after_a_gate(root.path());
        std::fs::create_dir_all(&old).unwrap();

        let err = ensure_gate_clone(&repo, &path, &mut vec![]).unwrap_err();

        let err = format!("{err:#}");
        assert!(err.contains("a clone loopherd made for "), "{err}");
        assert!(err.contains(old.to_str().unwrap()), "{err}");
        assert!(err.contains("delete it by hand"), "{err}");
        assert!(path.join("from-the-old-gate").exists());
    }

    #[test]
    fn a_moved_repo_s_gate_clone_with_a_branch_or_another_origin_is_refused_untouched() {
        for (args, why) in [
            (
                &["checkout", "--quiet", "-b", "mine"][..],
                "has branch mine",
            ),
            (
                &["remote", "set-url", "origin", "/somewhere/else.git"][..],
                "a clone of /somewhere/else.git",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (repo, _, path) = moved_after_a_gate(root.path());
            git_in(&path, args);

            let err = ensure_gate_clone(&repo, &path, &mut vec![]).unwrap_err();

            assert!(format!("{err:#}").contains(why), "{err:#}");
            assert!(path.join("from-the-old-gate").exists());
        }
    }

    #[test]
    fn a_clone_of_another_origin_at_a_gate_path_is_refused_untouched() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        ensure_gate_clone(&repo, &path, &mut vec![]).unwrap();
        git_in(
            &path,
            &["remote", "set-url", "origin", "/somewhere/else.git"],
        );

        let err = ensure_gate_clone(&repo, &path, &mut vec![]).unwrap_err();

        assert!(
            format!("{err:#}").contains("a clone of /somewhere/else.git"),
            "{err:#}"
        );
        assert!(path.join(".git").is_dir());
    }

    /// Runs only as the child of [`default_branch_in_child`], which sets its repo.
    #[test]
    fn looks_up_origins_default_branch() {
        if let Some(repo) = std::env::var_os(CHILD_REPO) {
            match default_branch_and_warning(Path::new(&repo)) {
                Ok((branch, warning)) => eprintln!("default branch: {branch}, {warning:?}"),
                Err(e) => eprintln!("default branch failed: {e:#}"),
            }
        }
    }

    const CHILD_CLONE: &str = "LOOPHERD_TEST_CHILD_CLONE";

    /// Runs only as the child of [`in_child`], which sets its repo and clone.
    #[test]
    fn removes_a_clone_if_merged() {
        if let (Some(repo), Some(clone)) =
            (std::env::var_os(CHILD_REPO), std::env::var_os(CHILD_CLONE))
        {
            let removal = remove_if_merged(Path::new(&repo), Path::new(&clone));
            eprintln!("removal: {removal:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_whose_case_twin_a_global_ignorecase_would_hide_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        land_tracked_file(root.path(), &repo, "README");
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        std::fs::write(wt.join("readme"), "mine").unwrap();
        let global = root.path().join("gitconfig");
        std::fs::write(&global, "[core]\n\tignorecase = true\n").unwrap();

        let stderr = in_child(
            "removes_a_clone_if_merged",
            &repo,
            &[
                (CHILD_CLONE, path_str(&wt)),
                ("GIT_CONFIG_GLOBAL", path_str(&global)),
            ],
        );

        assert!(stderr.contains("removal: Ok(Kept("), "{stderr}");
        assert!(wt.join("readme").exists());
    }

    fn fetch_in_child(repo: &Path, env: &[(&str, &str)]) -> String {
        in_child("fetches_origin", repo, env)
    }

    fn default_branch_in_child(repo: &Path, env: &[(&str, &str)]) -> String {
        in_child("looks_up_origins_default_branch", repo, env)
    }

    /// Runs the child-only test `test` against `repo` in a process whose
    /// environment and global git config are clean apart from `env`.
    fn in_child(test: &str, repo: &Path, env: &[(&str, &str)]) -> String {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "--nocapture",
                &format!("worktree::tests::{test}"),
            ])
            .env(CHILD_REPO, repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for var in [
            "GIT_SSH_COMMAND",
            "GIT_SSH",
            "SSH_ASKPASS_REQUIRE",
            "SSH_ASKPASS",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "LOOPHERD_GIT_TIMEOUT",
        ] {
            child.env_remove(var);
        }
        let out = child.envs(env.iter().copied()).output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// The environment origin's transport sees when `repo` fetches in a child
    /// with `env`.
    fn transport_env(root: &Path, repo: &Path, env: &[(&str, &str)]) -> Vec<String> {
        let dump = root.join("transport-env");
        origin_runs(repo, &format!("sh -c env>{};false", dump.display()));
        fetch_in_child(repo, env);
        std::fs::read_to_string(dump)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("GIT_SSH"))
            .map(String::from)
            .collect()
    }

    const SSH_HINT: &str = "hint: if ssh needed a passphrase or host-key prompt, set \
                            SSH_ASKPASS_REQUIRE=prefer (with SSH_ASKPASS and a display) \
                            to allow a GUI one";

    /// Points origin at a transport that writes `stderr` and fails.
    fn origin_fails_with(root: &Path, repo: &Path, stderr: &str) {
        let script = root.join("failing-origin");
        std::fs::write(&script, format!("printf '%s\\n' '{stderr}' >&2\nexit 1\n")).unwrap();
        origin_runs(repo, &format!("sh {}", script.display()));
    }

    #[test]
    fn an_ssh_failure_under_batch_mode_hints_how_to_allow_a_prompt() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        for stderr in [
            "git@example.com: Permission denied (publickey).",
            "Host key verification failed.",
            "Load key \"/home/me/.ssh/id_ed25519\": incorrect passphrase supplied",
        ] {
            origin_fails_with(root.path(), &repo, stderr);

            let out = fetch_in_child(&repo, &[]);

            assert!(out.contains(&format!("{stderr}\n")), "{out}");
            assert!(out.contains(&format!("\n{SSH_HINT}\n")), "{out}");
        }
    }

    #[test]
    fn a_failure_that_isnt_ssh_gets_no_hint() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        origin_fails_with(root.path(), &repo, "fatal: repository not found");

        let out = fetch_in_child(&repo, &[]);

        assert!(out.contains("fatal: repository not found"), "{out}");
        assert!(!out.contains("hint:"), "{out}");
    }

    #[test]
    fn a_users_own_ssh_or_askpass_setting_gets_no_hint() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        origin_fails_with(root.path(), &repo, "Permission denied (publickey).");
        let cases: [&[(&str, &str)]; 4] = [
            &[("GIT_SSH_COMMAND", "my-ssh")],
            &[("GIT_SSH", "my-ssh")],
            &[("SSH_ASKPASS_REQUIRE", "force")],
            &[
                ("SSH_ASKPASS_REQUIRE", "prefer"),
                ("SSH_ASKPASS", "my-askpass"),
                ("DISPLAY", ":0"),
            ],
        ];
        for env in cases {
            let out = fetch_in_child(&repo, env);
            assert!(out.contains("Permission denied"), "{env:?}: {out}");
            assert!(!out.contains("hint:"), "{env:?}: {out}");
        }

        git_in(&repo, &["config", "core.sshCommand", "my-ssh"]);
        let out = fetch_in_child(&repo, &[]);
        assert!(out.contains("Permission denied"), "{out}");
        assert!(!out.contains("hint:"), "{out}");
    }

    #[test]
    fn a_timeout_gets_no_hint() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let script = root.path().join("hung-origin");
        std::fs::write(&script, "echo 'Permission denied' >&2\nsleep 30\n").unwrap();
        origin_runs(&repo, &format!("sh {}", script.display()));

        let out = fetch_in_child(&repo, &[("LOOPHERD_GIT_TIMEOUT", "1")]);

        assert!(out.contains("origin didn't answer within 1s"), "{out}");
        assert!(!out.contains("hint:"), "{out}");
    }

    #[test]
    fn an_ssh_failure_asking_for_the_default_branch_hints_in_the_warning() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        origin_fails_with(root.path(), &repo, "Permission denied (publickey).");

        let out = default_branch_in_child(&repo, &[]);

        assert!(
            out.contains(&format!(
                "warning: couldn't ask origin for its default branch \
                 (git ls-remote --symref origin HEAD: Permission denied (publickey).); \
                 using the local origin/HEAD, origin/main\\n{SSH_HINT}\")"
            )),
            "{out}"
        );
    }

    #[test]
    fn an_ssh_failure_setting_origins_head_hints_in_the_error() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["remote", "set-head", "origin", "--delete"]);
        origin_fails_with(root.path(), &repo, "Permission denied (publickey).");

        let out = default_branch_in_child(&repo, &[]);

        assert!(
            out.contains(
                "default branch failed: find origin's default branch: \
                 git remote set-head origin --auto: Permission denied (publickey).\n"
            ),
            "{out}"
        );
        assert!(out.contains(&format!("\n{SSH_HINT}\n")), "{out}");
    }

    #[test]
    fn remote_calls_make_ssh_fail_instead_of_prompting() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        assert_eq!(
            transport_env(root.path(), &repo, &[]),
            ["GIT_SSH_COMMAND=ssh -o BatchMode=yes"]
        );
    }

    #[test]
    fn a_users_git_ssh_command_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        assert_eq!(
            transport_env(root.path(), &repo, &[("GIT_SSH_COMMAND", "my-ssh")]),
            ["GIT_SSH_COMMAND=my-ssh"]
        );
    }

    #[test]
    fn a_users_git_ssh_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        assert_eq!(
            transport_env(root.path(), &repo, &[("GIT_SSH", "my-ssh")]),
            ["GIT_SSH=my-ssh"]
        );
    }

    #[test]
    fn a_users_ssh_askpass_require_keeps_its_prompt() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        assert_eq!(
            transport_env(root.path(), &repo, &[("SSH_ASKPASS_REQUIRE", "force")]),
            [] as [&str; 0]
        );
    }

    #[test]
    fn askpass_require_ignores_case_like_ssh() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let cases: [&[(&str, &str)]; 2] = [
            &[("SSH_ASKPASS_REQUIRE", "FORCE")],
            &[
                ("SSH_ASKPASS_REQUIRE", "Prefer"),
                ("SSH_ASKPASS", "my-askpass"),
                ("WAYLAND_DISPLAY", "wayland-0"),
            ],
        ];
        for env in cases {
            assert_eq!(
                transport_env(root.path(), &repo, env),
                [] as [&str; 0],
                "{env:?}"
            );
        }
    }

    #[test]
    fn a_preferred_askpass_keeps_its_prompt() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        assert_eq!(
            transport_env(
                root.path(),
                &repo,
                &[
                    ("SSH_ASKPASS_REQUIRE", "prefer"),
                    ("SSH_ASKPASS", "my-askpass"),
                    ("DISPLAY", ":0"),
                ]
            ),
            [] as [&str; 0]
        );
    }

    #[test]
    fn an_askpass_require_that_wont_prompt_still_gets_batch_mode() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let cases: [&[(&str, &str)]; 9] = [
            &[("SSH_ASKPASS_REQUIRE", "never")],
            &[("SSH_ASKPASS_REQUIRE", "")],
            &[("SSH_ASKPASS_REQUIRE", "bogus")],
            &[("SSH_ASKPASS_REQUIRE", "prefer")],
            &[("SSH_ASKPASS_REQUIRE", "prefer"), ("SSH_ASKPASS", "")],
            &[
                ("SSH_ASKPASS_REQUIRE", "never"),
                ("SSH_ASKPASS", "my-askpass"),
            ],
            &[("SSH_ASKPASS_REQUIRE", " force")],
            &[
                ("SSH_ASKPASS_REQUIRE", "prefer"),
                ("SSH_ASKPASS", "my-askpass"),
            ],
            &[
                ("SSH_ASKPASS_REQUIRE", "prefer"),
                ("SSH_ASKPASS", "my-askpass"),
                ("DISPLAY", ""),
                ("WAYLAND_DISPLAY", ""),
            ],
        ];
        for env in cases {
            assert_eq!(
                transport_env(root.path(), &repo, env),
                ["GIT_SSH_COMMAND=ssh -o BatchMode=yes"],
                "{env:?}"
            );
        }
    }

    #[test]
    fn a_repos_core_ssh_command_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["config", "core.sshCommand", "my-ssh"]);
        assert_eq!(transport_env(root.path(), &repo, &[]), [] as [&str; 0]);
    }

    #[test]
    fn a_global_core_ssh_command_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let global = root.path().join("gitconfig");
        std::fs::write(&global, "[core]\n\tsshCommand = my-ssh\n").unwrap();
        let global = global.to_str().unwrap();
        assert_eq!(
            transport_env(root.path(), &repo, &[("GIT_CONFIG_GLOBAL", global)]),
            [] as [&str; 0]
        );
    }

    #[test]
    fn a_config_that_cant_be_read_is_not_overridden() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let global = root.path().join("gitconfig");
        std::fs::write(&global, "[core]\n\tsshCommand = my-ssh\n[broken\n").unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = root.path().join("git.log");
        let real_git = Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real_git = String::from_utf8(real_git.stdout).unwrap();
        crate::test_fakes::executable(
            &bin.join("git"),
            format!(
                "#!/bin/sh\necho \"$* ${{GIT_SSH_COMMAND-unset}}\" >>{}\nexec {} \"$@\"\n",
                log.display(),
                real_git.trim()
            ),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());

        let stderr = fetch_in_child(
            &repo,
            &[
                ("PATH", &path),
                ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ],
        );

        assert!(stderr.contains("fatal: bad config line 3"), "{stderr}");
        let log = std::fs::read_to_string(log).unwrap();
        let fetch = log.lines().find(|l| l.contains(" fetch ")).unwrap();
        assert!(fetch.ends_with(" unset"), "{log}");
    }

    #[test]
    fn the_remote_timeout_comes_from_loopherd_git_timeout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        origin_runs(&repo, "sleep 30");
        let start = std::time::Instant::now();

        let stderr = fetch_in_child(&repo, &[("LOOPHERD_GIT_TIMEOUT", "1")]);

        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        assert!(
            stderr.contains(
                "fetch failed: git fetch --quiet origin: origin didn't answer within 1s;"
            ),
            "{stderr}"
        );
    }

    #[test]
    fn a_bad_loopherd_git_timeout_is_named_in_the_error() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        for bad in ["2m", "0", "", "86401", "18446744073709551615"] {
            let stderr = fetch_in_child(&repo, &[("LOOPHERD_GIT_TIMEOUT", bad)]);
            assert!(
                stderr.contains(&format!(
                    "fetch failed: LOOPHERD_GIT_TIMEOUT must be a whole number \
                     of seconds from 1 to 86400, not '{bad}'"
                )),
                "{stderr}"
            );
        }
    }

    #[test]
    fn a_loopherd_git_timeout_of_one_day_is_allowed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());

        let stderr = fetch_in_child(&repo, &[("LOOPHERD_GIT_TIMEOUT", "86400")]);

        assert_eq!(stderr.lines().last(), Some("fetched"), "{stderr}");
    }

    #[test]
    fn a_default_branch_lookup_that_times_out_is_an_error_not_a_warning() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        origin_runs(&repo, "sleep 30");

        let stderr = default_branch_in_child(&repo, &[("LOOPHERD_GIT_TIMEOUT", "1")]);

        assert!(
            stderr.contains(
                "default branch failed: git ls-remote --symref origin HEAD: \
                 origin didn't answer within 1s;"
            ),
            "{stderr}"
        );
        assert!(!stderr.contains("warning"), "{stderr}");
    }

    /// A `PATH` holding only `tools`, linked from where they're found now.
    fn path_with_only(dir: &Path, tools: &[&str]) -> String {
        std::fs::create_dir(dir).unwrap();
        for tool in tools {
            let found = Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .unwrap();
            let found = String::from_utf8(found.stdout).unwrap();
            std::os::unix::fs::symlink(found.trim(), dir.join(tool)).unwrap();
        }
        dir.to_str().unwrap().to_string()
    }

    /// Whether `pid` has exited, waiting up to a few seconds for it to.
    fn exits_soon(pid: &str) -> bool {
        let stat = format!("/proc/{pid}/stat");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match std::fs::read_to_string(&stat) {
                Err(_) => return true,
                Ok(s) if s.rsplit(')').next().unwrap().trim_start().starts_with('Z') => {
                    return true;
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        false
    }

    #[test]
    fn a_timeout_kills_the_transports_helpers_without_a_kill_binary() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let pidfile = root.path().join("helper.pid");
        let transport = root.path().join("transport");
        crate::test_fakes::executable(
            &transport,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! >{}\nwait\n",
                pidfile.display()
            ),
        );
        origin_runs(&repo, transport.to_str().unwrap());
        let path = path_with_only(&root.path().join("bin"), &["git", "sh", "sleep"]);

        // A timeout that beats the transport to its pidfile kills the helper
        // unrecorded, along with the rest of the group; retry with a longer one.
        let helper = [1, 2, 4, 8, 16]
            .into_iter()
            .find_map(|secs| {
                let secs = secs.to_string();
                let stderr =
                    fetch_in_child(&repo, &[("PATH", &path), ("LOOPHERD_GIT_TIMEOUT", &secs)]);
                assert!(
                    stderr.contains(&format!("didn't answer within {secs}s")),
                    "{stderr}"
                );
                // Empty when the kill lands between the shell's open and its write.
                std::fs::read_to_string(&pidfile)
                    .ok()
                    .filter(|pid| !pid.trim().is_empty())
            })
            .expect("the transport never recorded its helper");
        assert!(
            exits_soon(helper.trim()),
            "helper {helper} outlived the timeout"
        );
    }

    const WARN_TWICE_REPO: &str = "LOOPHERD_TEST_WARN_TWICE_REPO";

    /// Runs only as the child of the test below, which sets its repo.
    #[test]
    fn looks_up_the_default_branch_twice() {
        if let Some(repo) = std::env::var_os(WARN_TWICE_REPO) {
            default_branch(Path::new(&repo)).unwrap();
            default_branch(Path::new(&repo)).unwrap();
        }
    }

    #[test]
    fn a_stale_origin_head_warns_on_stderr_once_per_run() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        move_origin_default(root.path(), "staging");
        git_in(&repo, &["fetch", "--quiet", "origin"]);

        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("worktree::tests::looks_up_the_default_branch_twice")
            .env(WARN_TWICE_REPO, &repo)
            .output()
            .unwrap();

        let stderr = String::from_utf8_lossy(&out.stderr);
        let warnings = stderr
            .lines()
            .filter(|l| l.starts_with("warning: origin's default branch is origin/staging"))
            .count();
        assert_eq!(warnings, 1, "{stderr}");
    }

    const RELATIVE_CWD: &str = "LOOPHERD_TEST_RELATIVE_CWD";

    /// The stdout of `test`, run alone in a child whose cwd is `cwd`.
    fn run_child_in(cwd: &Path, test: &str) -> String {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", test])
            .env(RELATIVE_CWD, "1")
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Runs only as the child of the test below, from a repo's subdirectory.
    #[test]
    fn prints_the_checkout_root_of_dot() {
        if std::env::var_os(RELATIVE_CWD).is_some() {
            println!("root={}", checkout_root(Path::new(".")).unwrap().display());
        }
    }

    #[test]
    fn checkout_root_of_dot_from_a_subdirectory_is_the_repo_root() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let sub = repo.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();

        let out = run_child_in(&sub, "worktree::tests::prints_the_checkout_root_of_dot");

        let want = format!("root={}\n", repo.canonicalize().unwrap().display());
        assert!(out.contains(&want), "{out}");
    }

    /// Runs only as the child of the test below, from a repo's main checkout.
    #[test]
    fn prints_the_branch_of_worktree_feat_x_named_from_dot() {
        if std::env::var_os(RELATIVE_CWD).is_some() {
            let worktree = Path::new("../worktrees/feat-x").canonicalize().unwrap();
            let branch = git_at(Path::new("."), &worktree, &["branch", "--show-current"]);
            println!("branch={}", branch.unwrap().trim());
        }
    }

    #[test]
    fn git_in_a_worktree_of_a_repo_named_by_a_relative_path_reads_that_repo() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        ensure_worktree(&repo, "feat/x", None).unwrap();

        let out = run_child_in(
            &repo,
            "worktree::tests::prints_the_branch_of_worktree_feat_x_named_from_dot",
        );

        assert!(out.contains("branch=feat/x\n"), "{out}");
    }

    #[test]
    fn removing_a_worktree_of_a_sparse_repo_refuses_a_config_worktree_planted_in_its_admin_dir() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git(&repo, &["sparse-checkout", "init", "--cone"]).unwrap();
        let wt = linked_worktree(&repo, "feat/x");
        let Plan::Clear(clearing) =
            plan_clear(&repo, Some(&wt), Some("feat/x"), Fate::Clear, &nobody).unwrap()
        else {
            panic!("expected a clear plan");
        };
        let ran = root.path().join("ran");
        let admin = repo.join(".git/worktrees/feat-x/config.worktree");
        let planted = format!("[core]\n\tfsmonitor = touch {}; false\n", ran.display());
        std::fs::write(&admin, planted).unwrap();

        let result = clearing.remove_local();

        assert!(!ran.exists(), "{result:?}");
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("sets core.fsmonitor"), "{err}");
        assert!(wt.exists());
    }

    #[test]
    fn a_sparse_repo_whose_worktrees_dir_cant_be_read_gets_no_git_run_in_it() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git(&repo, &["sparse-checkout", "init", "--cone"]).unwrap();
        linked_worktree(&repo, "feat/x");
        let worktrees = repo.join(".git/worktrees");
        std::fs::set_permissions(&worktrees, std::fs::Permissions::from_mode(0o100)).unwrap();

        let result = git_at(&repo, &repo, &["status", "--short"]);

        std::fs::set_permissions(&worktrees, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains(&format!("read {}", worktrees.display())),
            "{err}"
        );
    }

    #[test]
    fn a_sparse_checkout_repo_gets_worktrees_made_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git(&repo, &["sparse-checkout", "init", "--cone"]).unwrap();
        assert!(repo.join(".git/config.worktree").exists());

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let removed = remove_if_merged(&repo, &wt);

        assert!(removed.is_ok(), "{removed:?}");
        assert!(!wt.exists());
    }

    #[test]
    fn repo_root_from_a_subdirectory_is_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let sub = repo.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(repo_root(&sub).unwrap(), repo.canonicalize().unwrap());
    }

    #[test]
    fn repo_root_from_a_subdirectory_ignores_a_planted_commondir() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let elsewhere = root.path().join("elsewhere");
        git(
            root.path(),
            &["init", "--quiet", elsewhere.to_str().unwrap()],
        )
        .unwrap();
        let planted = format!("{}\n", elsewhere.join(".git").display());
        std::fs::write(repo.join(".git/commondir"), planted).unwrap();
        let sub = repo.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();

        assert_eq!(repo_root(&sub).unwrap(), repo.canonicalize().unwrap());
    }

    #[test]
    fn a_repo_that_reads_config_worktree_files_gets_no_git_run_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let ran = root.path().join("ran");
        let fsmonitor = format!("core.fsmonitor = touch {}; false\n", ran.display());
        let admin = repo.join(".git/worktrees/feat-x/config.worktree");
        std::fs::write(admin, format!("[core]\n{}", fsmonitor.replace("core.", ""))).unwrap();

        let result = remove_if_merged(&repo, &wt);

        assert!(!ran.exists(), "{result:?}");
        let err = result.unwrap_err();
        assert!(
            format!("{err:#}").contains("sets core.fsmonitor"),
            "{err:#}"
        );
        assert!(wt.exists());
    }

    #[test]
    fn a_config_worktree_hiding_a_setting_past_a_mebibyte_gets_no_git_run_in_it() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let ran = root.path().join("ran");
        let padding = "# padding\n".repeat(110_000);
        let admin = repo.join(".git/worktrees/feat-x/config.worktree");
        std::fs::write(
            admin,
            format!(
                "[core]\n\tsparseCheckout = true\n{padding}\tfsmonitor = touch {}; false\n",
                ran.display()
            ),
        )
        .unwrap();

        let result = remove_if_merged(&repo, &wt);

        assert!(!ran.exists(), "{result:?}");
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("too big to check"), "{err}");
        assert!(wt.exists());
    }

    /// A sparse-checkout `config.worktree` padded with a comment to `len` bytes.
    fn sparse_config_worktree_of(len: usize) -> String {
        let setting = "[core]\n\tsparseCheckout = true\n";
        let comment = "#".repeat(len - setting.len() - 1);
        format!("{setting}{comment}\n")
    }

    #[test]
    fn a_config_worktree_of_exactly_a_mebibyte_is_checked_and_accepted() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        linked_worktree(&repo, "feat/x");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let admin = repo.join(".git/worktrees/feat-x/config.worktree");
        std::fs::write(&admin, sparse_config_worktree_of(1 << 20)).unwrap();
        assert_eq!(std::fs::metadata(&admin).unwrap().len(), 1 << 20);

        PinnedGit::new(&repo).unwrap();
    }

    #[test]
    fn a_config_worktree_one_byte_past_a_mebibyte_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        linked_worktree(&repo, "feat/x");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let admin = repo.join(".git/worktrees/feat-x/config.worktree");
        std::fs::write(&admin, sparse_config_worktree_of((1 << 20) + 1)).unwrap();

        let err = format!("{:#}", PinnedGit::new(&repo).err().unwrap());

        assert!(err.contains("too big to check"), "{err}");
    }

    #[test]
    fn pinned_git_reads_each_admin_dir_once_however_the_repo_or_gitdir_is_spelled() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let below_root = |p: &Path| p.strip_prefix(root.path()).unwrap().to_path_buf();
        let up = "../".repeat(below_root(&wt).components().count());
        let admin = below_root(&repo).join(".git/worktrees/feat-x");
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {up}{}\n", admin.display()),
        )
        .unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();

        for spelled in [&repo, &link] {
            let pinned = PinnedGit::new(spelled).unwrap();
            let planted = repo.join(".git/worktrees/feat-x/config.worktree");
            std::fs::write(&planted, "[core]\n\tfsmonitor = true\n").unwrap();

            let checked = pinned.command(&wt);

            std::fs::remove_file(&planted).unwrap();
            assert!(
                checked.is_ok(),
                "{}: {:#}",
                spelled.display(),
                checked.unwrap_err()
            );
        }
    }

    #[test]
    fn a_checkout_whose_git_dir_lies_outside_the_common_dir_has_its_own_config_checked() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        git(&repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        let redirected = root.path().join("gd");
        std::fs::create_dir(&redirected).unwrap();
        let planted = redirected.join("config.worktree");
        std::fs::write(&planted, "[core]\n\tfsmonitor = true\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", redirected.display()),
        )
        .unwrap();

        let err = PinnedGit::new(&repo).unwrap().command(&wt).unwrap_err();

        assert!(
            format!("{err:#}").contains(&planted.display().to_string()),
            "{err:#}"
        );
    }

    #[test]
    fn repo_root_from_a_linked_worktree_is_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/new");
        assert_eq!(repo_root(&wt).unwrap(), repo.canonicalize().unwrap());
    }

    #[test]
    fn repo_root_outside_a_repo_names_the_repo_flag() {
        let root = tempfile::tempdir().unwrap();
        let err = repo_root(root.path()).unwrap_err();
        assert!(format!("{err:#}").contains("--repo"), "{err:#}");
    }

    #[test]
    fn reuses_an_existing_worktree_for_the_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let elsewhere = root.path().join("elsewhere");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/x",
                elsewhere.to_str().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(ensure_worktree(&repo, "feat/x", None).unwrap(), elsewhere);
    }

    /// A worktree on `feat/x` with two commits to `f`, pushed and landed on
    /// origin's `main` by `how`.
    fn landed(root: &Path, repo: &Path, how: &str) -> PathBuf {
        let wt = linked_worktree(repo, "feat/x");
        commit_file(&wt, "f", "one\n");
        commit_file(&wt, "f", "one\ntwo\n");
        push_head(&wt, "feat/x");
        land_on_origin(root, "feat/x", how);
        wt
    }

    #[test]
    fn a_squash_merged_or_merge_committed_worktree_is_removed_with_its_branch() {
        for how in ["--squash", "--no-ff"] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = landed(root.path(), &repo, how);

            assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
            assert!(!wt.exists(), "{how}");
            assert!(!has_branch(&repo, "feat/x"), "{how}");
        }
    }

    #[test]
    fn a_squash_merged_worktree_with_a_later_commit_is_kept_as_not_all_in_main() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        commit_file(&wt, "g", "after the squash\n");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_squash_merged_worktree_whose_lines_main_changed_since_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        commit_file(&next, "f", "one\nchanged\n");
        push_head(&next, "feat/next");
        merge_on_origin(root.path(), "feat/next");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_worktree_whose_change_a_keep_ours_merge_driver_would_discard_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        commit_file(&wt, "f", "one\ntwo\nmine\n");
        std::fs::write(repo.join(".git/info/attributes"), "f merge=ours\n").unwrap();
        git_in(&repo, &["config", "merge.ours.driver", "true"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_worktree_whose_change_a_default_keep_ours_merge_driver_would_discard_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        commit_file(&wt, "f", "one\ntwo\nmine\n");
        git_in(&repo, &["config", "merge.keep.driver", "true"]);
        git_in(&repo, &["config", "merge.default", "keep"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_worktree_whose_change_main_renamed_into_a_keep_ours_path_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let seed = ensure_worktree(&repo, "feat/p", None).unwrap();
        commit_file(&seed, "p", "1\n2\n3\n4\n5\n6\n7\n8\n");
        push_head(&seed, "feat/p");
        land_on_origin(root.path(), "feat/p", "--ff-only");
        let wt = linked_worktree(&repo, "feat/x");
        commit_file(&wt, "p", "1\n2\n3\n4\n5\n6\n7\n8\nheadwork\n");
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        git_in(&next, &["mv", "p", "q"]);
        commit_file(&next, "q", "renamed\n2\n3\n4\n5\n6\n7\n8\n");
        push_head(&next, "feat/next");
        land_on_origin(root.path(), "feat/next", "--ff-only");
        std::fs::write(repo.join(".git/info/attributes"), "q merge=keep\n").unwrap();
        git_in(&repo, &["config", "merge.keep.driver", "true"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_squash_merged_worktree_is_removed_after_main_adds_a_path_with_a_merge_attribute() {
        let setups: [(&str, &[(&str, &str)]); 3] = [
            ("*.png binary\n", &[]),
            ("*.png merge=ours\n", &[("merge.ours.driver", "true")]),
            (
                "",
                &[("merge.keep.driver", "true"), ("merge.default", "keep")],
            ),
        ];
        for (attributes, config) in setups {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let wt = landed(root.path(), &repo, "--squash");
            let next = ensure_worktree(&repo, "feat/next", None).unwrap();
            commit_file(&next, "logo.png", "\0png\n");
            push_head(&next, "feat/next");
            land_on_origin(root.path(), "feat/next", "--ff-only");
            std::fs::write(repo.join(".git/info/attributes"), attributes).unwrap();
            for (key, value) in config {
                git_in(&repo, &["config", key, value]);
            }

            assert_eq!(
                remove_if_merged(&repo, &wt).unwrap(),
                Removal::Removed,
                "{attributes:?} {config:?}"
            );
        }
    }

    #[test]
    fn a_worktree_whose_change_main_moved_past_diffs_rename_limit_into_a_keep_ours_path_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let seed = ensure_worktree(&repo, "feat/seed", None).unwrap();
        std::fs::create_dir_all(seed.join("a")).unwrap();
        std::fs::create_dir_all(seed.join("src")).unwrap();
        for n in 0..1001 {
            std::fs::write(seed.join(format!("a/f{n}")), format!("{n}\n2\n3\n4\n")).unwrap();
        }
        commit_file(&seed, "src/conf", "1\n2\n3\n4\n5\n");
        git_in(&seed, &["add", "a"]);
        commit(&seed, "seed");
        push_head(&seed, "feat/seed");
        land_on_origin(root.path(), "feat/seed", "--ff-only");
        let wt = linked_worktree(&repo, "feat/x");
        commit_file(&wt, "src/conf", "1\nheadwork\n3\n4\n5\n");
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        git_in(&next, &["mv", "a", "b"]);
        std::fs::create_dir_all(next.join("vendor")).unwrap();
        git_in(&next, &["mv", "src/conf", "vendor/settings"]);
        for n in 0..1001 {
            let moved = format!("b/f{n}");
            std::fs::rename(next.join(&moved), next.join(format!("b/g{n}"))).unwrap();
            std::fs::write(
                next.join(format!("b/g{n}")),
                format!("{n}\n2\n3\n4\nmore\n"),
            )
            .unwrap();
        }
        commit_file(&next, "vendor/settings", "0\n1\n2\n3\n4\n5\n");
        git_in(&next, &["add", "-A"]);
        commit(&next, "move");
        push_head(&next, "feat/next");
        land_on_origin(root.path(), "feat/next", "--ff-only");
        std::fs::write(repo.join(".git/info/attributes"), "vendor/* merge=keep\n").unwrap();
        git_in(&repo, &["config", "merge.keep.driver", "true"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
    }

    #[test]
    fn a_worktree_whose_added_file_main_moved_by_a_directory_rename_into_a_keep_ours_path_is_kept()
    {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let seed = ensure_worktree(&repo, "feat/seed", None).unwrap();
        std::fs::create_dir_all(seed.join("a")).unwrap();
        for n in 1..=3 {
            commit_file(&seed, &format!("a/{n}"), &format!("{n}\n"));
        }
        push_head(&seed, "feat/seed");
        land_on_origin(root.path(), "feat/seed", "--ff-only");
        let wt = linked_worktree(&repo, "feat/x");
        commit_file(&wt, "a/new", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        commit_file(&wt, "a/new", "one\nunmerged work\n");
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        git_in(&next, &["mv", "a", "vendor"]);
        commit(&next, "move");
        push_head(&next, "feat/next");
        land_on_origin(root.path(), "feat/next", "--ff-only");
        std::fs::write(repo.join(".git/info/attributes"), "vendor/* merge=keep\n").unwrap();
        git_in(&repo, &["config", "merge.keep.driver", "true"]);
        git_in(&repo, &["config", "merge.directoryRenames", "true"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_worktree_that_rewrote_a_binary_file_after_its_squash_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        commit_file(&wt, "b", "\0one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        commit_file(&wt, "b", "\0two\n");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_squash_merged_worktree_changing_more_paths_than_argv_holds_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        let blob = git(&wt, &["hash-object", "-w", "--stdin"]).unwrap();
        let index: String = (0..25_000)
            .map(|n| format!("100644 blob {}\td/{n:0>100}\n", blob.trim()))
            .collect();
        let mut update = Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut update.stdin.take().unwrap(), index.as_bytes()).unwrap();
        assert!(update.wait().unwrap().success());
        git_in(&wt, &["checkout", "--", "d"]);
        commit(&wt, "many paths");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        std::fs::write(repo.join(".git/info/attributes"), "d/* merge=ours\n").unwrap();

        assert_eq!(remove_if_merged(&repo, &wt).unwrap(), Removal::Removed);
    }

    #[test]
    fn a_worktree_whose_merge_git_cannot_check_is_kept_naming_the_git_version() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        git_in(&repo, &["config", "merge.conflictStyle", "bogus"]);
        let version = git(&repo, &["--version"]).unwrap();

        let Removal::Kept(reason) = remove_if_merged(&repo, &wt).unwrap() else {
            panic!("removed");
        };
        assert!(reason.contains("feat/x"), "{reason}");
        assert!(reason.contains(version.trim()), "{reason}");
        assert!(wt.exists());
        let Plan::Taken(reason) = clear(&repo, None, Fate::Clear) else {
            panic!("not taken");
        };
        assert!(reason.contains(version.trim()), "{reason}");
        assert!(matches!(
            clear(&repo, None, Fate::Drop),
            Plan::Clear(Clearing { dropped: 2, .. })
        ));
    }

    #[test]
    fn a_merge_tree_failure_names_git_2_38_only_when_write_tree_was_rejected() {
        let old = merge_tree_failure("git version 2.37.0", "fatal: unknown rev --write-tree");
        assert!(old.contains("new in git 2.38"), "{old}");
        assert!(old.contains("git version 2.37.0"), "{old}");

        let current = merge_tree_failure("git version 2.43.0", "fatal: bad config");
        assert!(!current.contains("2.38"), "{current}");
        assert!(current.contains("git version 2.43.0"), "{current}");
        assert!(current.contains("fatal: bad config"), "{current}");
    }

    #[test]
    fn a_worktree_whose_merge_current_git_cannot_check_is_kept_without_naming_git_2_38() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        git_in(&repo, &["config", "merge.conflictStyle", "bogus"]);

        let Removal::Kept(reason) = remove_if_merged(&repo, &wt).unwrap() else {
            panic!("removed");
        };
        assert!(!reason.contains("2.38"), "{reason}");
        assert!(reason.contains("bogus"), "{reason}");
    }

    #[test]
    fn a_worktree_whose_merge_attributes_git_cannot_read_is_kept_naming_check_attr() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        // Only check-attr, of the reap's git calls, reads the main checkout's index.
        std::fs::write(repo.join(".git/index"), "corrupt").unwrap();
        let version = git(&repo, &["--version"]).unwrap();

        let Removal::Kept(reason) = remove_if_merged(&repo, &wt).unwrap() else {
            panic!("removed");
        };
        assert!(reason.contains("check-attr"), "{reason}");
        assert!(reason.contains(version.trim()), "{reason}");
        assert!(wt.exists());
        assert!(has_branch(&repo, "feat/x"));
    }

    #[cfg(unix)]
    #[test]
    fn a_worktree_whose_non_utf8_path_a_raw_byte_keep_ours_pattern_would_discard_is_kept() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"\xffraw");
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        std::fs::write(wt.join(raw), "one\n").unwrap();
        git_in(&wt, &["add", "-A"]);
        commit(&wt, "raw");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        std::fs::write(next.join(raw), "one\nmain\n").unwrap();
        git_in(&next, &["add", "-A"]);
        commit(&next, "main changes raw");
        push_head(&next, "feat/next");
        land_on_origin(root.path(), "feat/next", "--ff-only");
        std::fs::write(repo.join(".git/info/attributes"), b"\xff* merge=ours\n").unwrap();
        git_in(&repo, &["config", "merge.ours.driver", "true"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_squash_merged_worktree_whose_directory_main_renamed_is_kept_under_directory_renames() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let seed = ensure_worktree(&repo, "feat/seed", None).unwrap();
        std::fs::create_dir_all(seed.join("a")).unwrap();
        for n in 1..=3 {
            commit_file(&seed, &format!("a/{n}"), &format!("{n}\n"));
        }
        push_head(&seed, "feat/seed");
        land_on_origin(root.path(), "feat/seed", "--ff-only");
        let wt = linked_worktree(&repo, "feat/x");
        commit_file(&wt, "a/new", "one\n");
        push_head(&wt, "feat/x");
        land_on_origin(root.path(), "feat/x", "--squash");
        let next = ensure_worktree(&repo, "feat/next", None).unwrap();
        git_in(&next, &["mv", "a", "vendor"]);
        commit(&next, "move");
        push_head(&next, "feat/next");
        land_on_origin(root.path(), "feat/next", "--ff-only");
        git_in(&repo, &["config", "merge.directoryRenames", "true"]);

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_gone_worktree_whose_merge_git_cannot_check_keeps_its_branch_naming_the_git_version() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        std::fs::remove_dir_all(&wt).unwrap();
        git_in(&repo, &["config", "merge.conflictStyle", "bogus"]);
        let version = git(&repo, &["--version"]).unwrap();

        let Some(Gone::Removed {
            kept_branch: Some((branch, reason)),
        }) = remove_if_gone(&repo, &wt).unwrap()
        else {
            panic!("branch not kept");
        };
        assert_eq!(branch, "feat/x");
        assert!(reason.contains(version.trim()), "{reason}");
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_squash_merged_branch_is_not_cleared_while_origin_holds_a_later_commit() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        commit_file(&wt, "g", "after the squash\n");
        push_head(&wt, "feat/x");
        git_in(&wt, &["reset", "--quiet", "--hard", "HEAD~1"]);

        assert_eq!(
            clear(&repo, None, Fate::Clear),
            Plan::Ahead {
                count: 3,
                base: "origin/main".into()
            }
        );
        assert!(on_origin(root.path(), "feat/x"));
    }

    #[test]
    fn a_squash_merged_origin_branch_is_not_cleared_while_the_worktree_holds_a_later_commit() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        commit_file(&wt, "g", "after the squash\n");

        assert_eq!(
            clear(&repo, None, Fate::Clear),
            Plan::Ahead {
                count: 3,
                base: "origin/main".into()
            }
        );
        assert!(wt.exists());
        assert!(has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_worktree_with_no_history_in_common_with_main_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/x");
        git_in(&wt, &["checkout", "--quiet", "--orphan", "feat/x2"]);
        commit_file(&wt, "f", "unrelated\n");

        assert_eq!(
            remove_if_merged(&repo, &wt).unwrap(),
            Removal::Kept("feat/x2's changes aren't all in origin/main".into())
        );
        assert!(has_branch(&repo, "feat/x2"));
    }

    #[test]
    fn a_squash_merged_worktree_whose_dir_is_gone_has_its_branch_deleted() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        std::fs::remove_dir_all(&wt).unwrap();

        assert_eq!(
            remove_if_gone(&repo, &wt).unwrap(),
            Some(Gone::Removed { kept_branch: None })
        );
        assert!(!has_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_squash_merged_branch_is_cleared_locally_and_on_origin() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");

        let cleared = clear(&repo, None, Fate::Clear);

        assert!(
            matches!(
                &cleared,
                Plan::Clear(Clearing {
                    remote: Some(_),
                    dropped: 0,
                    ..
                })
            ),
            "{cleared:?}"
        );
        assert!(!wt.exists());
        assert!(!has_branch(&repo, "feat/x"));
        assert!(!on_origin(root.path(), "feat/x"));
    }

    #[test]
    fn a_squash_merged_branch_pushed_on_after_the_squash_is_not_cleared() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = landed(root.path(), &repo, "--squash");
        commit_file(&wt, "g", "after the squash\n");
        push_head(&wt, "feat/x");

        assert_eq!(
            clear(&repo, None, Fate::Clear),
            Plan::Ahead {
                count: 3,
                base: "origin/main".into()
            }
        );
        assert!(wt.exists());
        assert!(on_origin(root.path(), "feat/x"));
    }

    /// Has origin move `branch` one commit on in `repo` when next asked,
    /// standing in for a push racing `--close`.
    fn move_branch_on_next_fetch(repo: &Path, branch: &str) {
        let serve = repo.with_file_name("moving-upload-pack");
        let script = format!(
            "#!/bin/sh\n\
             (\n\
             cd '{}' || exit\n\
             moved=$(git -c user.name=t -c user.email=t@t commit-tree '{branch}^{{tree}}' -p '{branch}' -m moved)\n\
             git update-ref 'refs/heads/{branch}' \"$moved\"\n\
             ) >&2\n\
             exec git-upload-pack \"$@\"\n",
            repo.display()
        );
        crate::test_fakes::executable(&serve, script);
        git_in(
            repo,
            &["config", "remote.origin.uploadpack", path_str(&serve)],
        );
    }

    #[test]
    fn remove_keeps_a_branch_that_moved_after_its_head_was_checked() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = linked_worktree(&repo, "feat/new");
        commit(&wt, "work");
        push_head(&wt, "feat/new");
        merge_on_origin(root.path(), "feat/new");
        let checked = head(&wt);
        move_branch_on_next_fetch(&repo, "feat/new");

        let err = remove_if_merged(&repo, &wt).unwrap_err();

        assert!(format!("{err:#}").contains("update-ref"), "{err:#}");
        assert!(has_branch(&repo, "feat/new"));
        assert_ne!(head_of(&repo, "feat/new"), checked);
    }

    #[test]
    fn a_base_that_moved_since_the_fetch_isn_t_called_missing() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let sha = head(&repo);
        let seed = root.path().join("seed");
        git_in(&seed, &["checkout", "--quiet", "feature/existing"]);
        commit(&seed, "moved");
        let origin = root.path().join("origin.git");
        git_in(
            &seed,
            &[
                "push",
                "--quiet",
                origin.to_str().unwrap(),
                "feature/existing",
            ],
        );

        let refused = merge_with_base(&repo, "gate", &sha, Some("feature/existing"))
            .err()
            .unwrap();

        let refused = format!("{refused:#}");
        assert!(!refused.contains("has no branch"), "{refused}");
        assert!(
            refused.contains("refused: origin's feature/existing is at"),
            "{refused}"
        );
    }
}

/// Each way loopherd runs git with hooks off, against a planted hook that would
/// run with them on: git in the main checkout and its linked worktrees (the
/// spawn, catch-up and gate fetches, the catch-up merge, and a detached
/// worktree's checkouts), in a gate's clone, and in a borrowed clone. Then a new
/// clone's first checkout, which runs hooks, but none its branch holds. D248
/// lists the git that runs with hooks on.
#[cfg(test)]
mod hooks_off_tests {
    use super::testing::*;
    use super::*;

    /// Plants `hook` in `hooks`; it touches the returned path when it runs.
    fn plant_hook(root: &Path, hooks: &Path, hook: &str) -> PathBuf {
        let ran = root.join("hook-ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", ran.display());
        std::fs::create_dir_all(hooks).unwrap();
        #[cfg(unix)]
        crate::test_fakes::executable(&hooks.join(hook), script);
        #[cfg(windows)]
        std::fs::write(hooks.join(hook), script).unwrap();
        ran
    }

    #[test]
    fn a_gate_runs_no_hook_left_in_its_clone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let sha = head(&repo);
        let gate = merge_with_base(&repo, "gate", &sha, None).unwrap().path;
        let ran = plant_hook(root.path(), &gate.join(".git/hooks"), "post-checkout");

        merge_with_base(&repo, "gate", &sha, None).unwrap();

        assert!(!ran.exists(), "a hook ran with hooks off");
        git_in(&gate, &["checkout", "--quiet", "--detach", &sha]);
        assert!(ran.exists(), "the hook runs with hooks on");
    }

    #[test]
    fn catching_up_a_linked_worktree_runs_no_hook_of_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (kept, answer) = behind_origin(root.path(), linked_worktree(&repo, "feat/x"));
        let behind = head(&kept);
        let ran = plant_hook(root.path(), &repo.join(".git/hooks"), "post-merge");

        ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&kept), answer);
        assert!(!ran.exists(), "a hook ran with hooks off");
        git_in(&kept, &["reset", "--quiet", "--hard", &behind]);
        git_in(&kept, &["merge", "--quiet", "--ff-only", &answer]);
        assert!(ran.exists(), "the hook runs with hooks on");
    }

    /// Moves origin's `main` one commit on, so the next fetch updates a ref, and
    /// returns that commit.
    fn move_origin_on(root: &Path) -> String {
        let seed = root.join("seed");
        commit(&seed, "moved on");
        let origin = root.join("origin.git");
        git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), "HEAD:main"],
        );
        head(&seed)
    }

    /// Checks that what the test ran left `ran`'s `reference-transaction` hook
    /// in `repo` alone, though it runs for a ref update with hooks on.
    fn assert_only_runs_with_hooks_on(repo: &Path, ran: &Path) {
        assert!(!ran.exists(), "a hook ran with hooks off");
        git_in(repo, &["update-ref", "refs/heads/control", "HEAD"]);
        assert!(ran.exists(), "the hook runs with hooks on");
    }

    #[test]
    fn the_fetch_for_a_new_branch_runs_no_hook_of_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let moved = move_origin_on(root.path());
        let hooks = repo.join(".git/hooks");
        let ran = plant_hook(root.path(), &hooks, "reference-transaction");

        let clone = ensure_worktree(&repo, "feat/x", None).unwrap();

        assert_eq!(head(&clone), moved);
        assert_only_runs_with_hooks_on(&repo, &ran);
    }

    #[test]
    fn the_fetch_to_catch_up_runs_no_hook_of_the_main_checkout() {
        let clone: fn(&Path) -> PathBuf = |repo| ensure_worktree(repo, "feat/x", None).unwrap();
        for make in [clone, |repo| linked_worktree(repo, "feat/x")] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let (kept, answer) = behind_origin(root.path(), make(&repo));
            let hooks = repo.join(".git/hooks");
            let ran = plant_hook(root.path(), &hooks, "reference-transaction");

            ensure_worktree(&repo, "feat/x", None).unwrap();

            assert_eq!(head(&kept), answer);
            assert_only_runs_with_hooks_on(&repo, &ran);
        }
    }

    #[test]
    fn looking_for_a_pushed_commit_runs_no_hook_of_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let moved = move_origin_on(root.path());
        let hooks = repo.join(".git/hooks");
        let ran = plant_hook(root.path(), &hooks, "reference-transaction");

        assert_eq!(pushed_commit(&repo, &moved).unwrap(), Some(moved));

        assert_only_runs_with_hooks_on(&repo, &ran);
    }

    #[test]
    fn a_detached_worktree_is_made_and_moved_with_no_hook_of_the_main_checkout() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let ran = plant_hook(root.path(), &repo.join(".git/hooks"), "post-checkout");

        ensure_detached_worktree(&repo, "lead-h").unwrap();
        let moved = move_origin_on(root.path());
        let wt = ensure_detached_worktree(&repo, "lead-h").unwrap();

        assert_eq!(head(&wt), moved);
        assert!(!ran.exists(), "a hook ran with hooks off");
        git_in(&wt, &["checkout", "--quiet", "--detach"]);
        assert!(ran.exists(), "the hook runs with hooks on");
    }

    const CHILD_REPO: &str = "LOOPHERD_TEST_HOOKS_CHILD_REPO";

    /// Runs only as the child of [`spawned_under`], which sets its repo.
    #[test]
    fn spawns_a_clone_for_its_parent() {
        if let Some(repo) = std::env::var_os(CHILD_REPO) {
            ensure_worktree(Path::new(&repo), "feat/x", None).unwrap();
        }
    }

    /// A new clone of `repo` on `feat/x`, made by a process whose global git
    /// config is `config`.
    pub(super) fn spawned_under(root: &Path, repo: &Path, config: &str) -> PathBuf {
        let global = root.join("gitconfig");
        std::fs::write(&global, config).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("worktree::hooks_off_tests::spawns_a_clone_for_its_parent")
            .env(CHILD_REPO, repo)
            .env("GIT_CONFIG_GLOBAL", &global)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let clone = worktree_path(repo, "feat/x");
        assert!(clone.exists(), "the child made no clone");
        clone
    }

    /// A path as a git config or a shell script spells it on either OS.
    fn slashed(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    /// Pushes a `feat/x` holding a `.githooks/post-checkout`, which touches the
    /// returned path, and a file whose filter `lfs_like` installs a `pre-push`
    /// where git looks for hooks, as git-lfs's does. Also returns that filter's
    /// config.
    fn push_hook_and_filtered_file(root: &Path, repo: &Path) -> (PathBuf, String) {
        let ran = plant_hook(root, &repo.join(".githooks"), "post-checkout");
        std::fs::write(repo.join(".gitattributes"), "*.bin filter=lfs_like\n").unwrap();
        std::fs::write(repo.join("asset.bin"), "asset\n").unwrap();
        git_in(repo, &["add", "."]);
        commit(repo, "a hook");
        push_head(repo, "feat/x");
        let smudge = root.join("smudge");
        std::fs::write(
            &smudge,
            "hooks=$(git rev-parse --git-path hooks) && mkdir -p \"$hooks\" &&\n\
             echo '# lfs_like' >\"$hooks/pre-push\" && cat\n",
        )
        .unwrap();
        let filter = format!(
            "[filter \"lfs_like\"]\n\tsmudge = sh '{}'\n\trequired = true\n",
            slashed(&smudge)
        );
        (ran, filter)
    }

    /// Spawns on a branch holding a hook in `.githooks`, under a global
    /// `core.hooksPath` that `hooks_path` gives for the test's root and the
    /// clone's path, and checks that only the filter's own hook is there to run.
    fn assert_runs_no_hook_of_the_branch(hooks_path: impl Fn(&Path, &Path) -> String) {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let (ran, filter) = push_hook_and_filtered_file(root.path(), &repo);
        let hooks_path = hooks_path(root.path(), &worktree_path(&repo, "feat/x"));
        let config = format!("{filter}[core]\n\thooksPath = {hooks_path}\n");

        let clone = spawned_under(root.path(), &repo, &config);

        assert!(!ran.exists(), "the branch's hook ran from {hooks_path}");
        assert_eq!(
            std::fs::read_to_string(clone.join(".git/hooks/pre-push")).unwrap(),
            "# lfs_like\n",
            "{hooks_path}"
        );
        std::fs::create_dir_all(root.path().join("missing")).unwrap();
        let on = format!("core.hooksPath={hooks_path}");
        git_in(&clone, &["-c", &on, "checkout", "--quiet", "--detach"]);
        assert!(ran.exists(), "the hook runs from {hooks_path}");
    }

    #[test]
    fn a_first_checkout_runs_no_hook_the_branch_holds_but_keeps_a_filters_own() {
        assert_runs_no_hook_of_the_branch(|_, _| ".githooks".into());
        assert_runs_no_hook_of_the_branch(|_, clone| slashed(&clone.join(".githooks")));
    }

    #[cfg(unix)]
    #[test]
    fn a_first_checkout_runs_no_hook_the_branch_holds_through_a_link_or_a_missing_folder() {
        assert_runs_no_hook_of_the_branch(|root, clone| {
            let link = root.join("link");
            std::os::unix::fs::symlink(clone.join(".githooks"), &link).unwrap();
            slashed(&link)
        });
        // The filter's `mkdir -p` makes `missing`, so the path then leads there.
        assert_runs_no_hook_of_the_branch(|root, clone| {
            let from_root = clone.strip_prefix(root).unwrap();
            slashed(&root.join("missing/..").join(from_root).join(".githooks"))
        });
    }

    /// Where a member's git, under the global config [`spawned_under`] wrote,
    /// looks for its `pre-push`.
    fn members_pre_push(root: &Path, clone: &Path) -> PathBuf {
        let out = Command::new("git")
            .arg("-C")
            .arg(clone)
            .args(["rev-parse", "--git-path", "hooks/pre-push"])
            .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
            .output()
            .unwrap();
        assert!(out.status.success());
        clone.join(String::from_utf8(out.stdout).unwrap().trim())
    }

    #[test]
    fn a_first_checkout_keeps_the_users_own_absolute_hooks_folder_even_a_missing_one() {
        for exists in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let (_, filter) = push_hook_and_filtered_file(root.path(), &repo);
            let hooks = root.path().join("users/hooks");
            if exists {
                std::fs::create_dir_all(&hooks).unwrap();
            }
            let config = format!("{filter}[core]\n\thooksPath = {}\n", slashed(&hooks));

            let clone = spawned_under(root.path(), &repo, &config);

            let pre_push = members_pre_push(root.path(), &clone);
            assert_eq!(pre_push, hooks.join("pre-push"));
            assert_eq!(
                std::fs::read_to_string(&pre_push).unwrap_or_default(),
                "# lfs_like\n",
                "folder there before: {exists}"
            );
        }
    }

    #[test]
    fn git_in_a_borrowed_clone_runs_no_hook() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let clone = ensure_worktree(&repo, "feat/x", None).unwrap();
        let borrowed = Borrowed::new(&repo, &clone).unwrap();
        let hooks = borrowed.dir.path().join("hooks");
        let ran = plant_hook(root.path(), &hooks, "post-checkout");
        let checkout = ["checkout", "--quiet", "--detach"];

        borrowed.git(&checkout).unwrap();

        assert!(!ran.exists(), "a hook ran with hooks off");
        let on = format!("core.hooksPath={}", hooks.display());
        borrowed
            .git(&[&["-c", on.as_str()][..], &checkout].concat())
            .unwrap();
        assert!(ran.exists(), "the hook runs with hooks on");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::testing::{git, *};
    use super::*;

    #[test]
    fn hooks_stay_off_after_git_lfs_installs_its_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "--quiet"]).unwrap();
        std::fs::write(
            repo.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(repo.join("asset.bin"), "a large asset\n").unwrap();
        git(repo, &["add", "."]).unwrap();
        commit(repo, "asset");
        let stored = git(repo, &["cat-file", "-p", "HEAD:asset.bin"]).unwrap();
        assert!(
            stored.starts_with("version https://git-lfs.github.com/spec/v1"),
            "git-lfs didn't clean asset.bin: {stored}"
        );
        let ran = repo.join("hook-ran");
        std::fs::write(
            repo.join(".git/hooks/pre-commit"),
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", ran.display()),
        )
        .unwrap();
        std::fs::remove_file(repo.join("asset.bin")).unwrap();

        // The smudge is where git-lfs installs its hooks into core.hooksPath.
        let smudge = ["checkout", "--quiet", "--", "asset.bin"];
        git(repo, &[&NO_HOOKS[..], &smudge].concat()).unwrap();
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "-qm",
            "x",
        ];
        git(repo, &[&NO_HOOKS[..], &commit].concat()).unwrap();

        assert_eq!(
            std::fs::read_to_string(repo.join("asset.bin")).unwrap(),
            "a large asset\n"
        );
        assert!(!ran.exists(), "a hook ran with hooks off");
        assert!(git(repo, &commit).is_err(), "the hook runs with hooks on");
        assert!(ran.exists());
    }

    /// Its first checkout keeps hooks on, for git-lfs to install the
    /// `pre-push` that uploads a member's LFS objects (D248): in the clone's own
    /// folder, also under a global hooksPath naming one in the work tree, else
    /// in the absolute one the user named, though it's missing.
    #[test]
    fn a_new_clone_of_an_lfs_repo_gets_git_lfs_own_hooks() {
        // The child's global config stands in for the runner's.
        let lfs = "[filter \"lfs\"]\n\tprocess = git-lfs filter-process\n\
                   \tsmudge = git-lfs smudge -- %f\n\tclean = git-lfs clean -- %f\n\
                   \trequired = true\n";
        for hooks_path in ["", ".githooks", "missing"] {
            let root = tempfile::tempdir().unwrap();
            let users = root.path().join("users/hooks");
            let hooks_path = match hooks_path {
                "" => String::new(),
                "missing" => format!(
                    "[core]\n\thooksPath = {}\n",
                    users.display().to_string().replace('\\', "/")
                ),
                relative => format!("[core]\n\thooksPath = {relative}\n"),
            };
            let repo = repo_with_origin(root.path());
            std::fs::write(
                repo.join(".gitattributes"),
                "*.bin filter=lfs diff=lfs merge=lfs -text\n",
            )
            .unwrap();
            std::fs::write(repo.join("asset.bin"), "a large asset\n").unwrap();
            git_in(&repo, &["add", "."]);
            commit(&repo, "asset");
            push_head(&repo, "main");
            let config = format!("{lfs}{hooks_path}");

            let clone = super::hooks_off_tests::spawned_under(root.path(), &repo, &config);

            assert_eq!(
                std::fs::read_to_string(clone.join("asset.bin")).unwrap(),
                "a large asset\n"
            );
            assert!(!clone.join(".githooks").exists());
            let hooks = match hooks_path.contains("users/hooks") {
                true => users,
                false => clone.join(".git/hooks"),
            };
            let pre_push = std::fs::read_to_string(hooks.join("pre-push")).unwrap();
            assert!(pre_push.contains("git lfs pre-push"), "{pre_push}");
        }
    }

    #[test]
    fn hooks_stay_off_with_an_exe_hook_in_a_real_nul_folder() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "--quiet"]).unwrap();
        std::fs::write(repo.join("file"), "x\n").unwrap();
        git(repo, &["add", "."]).unwrap();
        commit(repo, "file");
        git(repo, &["config", "core.protectNTFS", "false"]).unwrap();
        // Only a verbatim path makes a folder Windows reserves the name of.
        let nul = repo.canonicalize().unwrap().join("NUL");
        std::fs::create_dir(&nul).unwrap();
        // whoami refuses the three arguments git hands post-checkout, so the
        // checkout fails if the hook runs.
        let whoami = Path::new(&std::env::var("SystemRoot").unwrap()).join(r"System32\whoami.exe");
        std::fs::copy(whoami, nul.join("post-checkout.exe")).unwrap();
        let checkout = ["checkout", "--quiet", "HEAD"];

        let off = git(repo, &[&NO_HOOKS[..], &checkout].concat());

        assert!(
            off.is_ok(),
            "a hook ran with hooks off: {:#}",
            off.unwrap_err()
        );
        let bare = [&["-c", "core.hooksPath=NUL"][..], &checkout].concat();
        assert!(
            git(repo, &bare).is_err(),
            "the hook runs from a relative NUL"
        );
        // A copy of whoami may refuse without a message, so what shows the
        // failure was the hook's is that it goes when the hook does.
        std::fs::remove_file(nul.join("post-checkout.exe")).unwrap();
        git(repo, &bare).unwrap();
    }

    #[test]
    fn git_runs_in_a_repo_spelled_with_the_verbatim_prefix() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let verbatim = repo.canonicalize().unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));

        let url = super::git(&verbatim, &["remote", "get-url", "origin"]);

        assert!(url.is_ok(), "{:#}", url.unwrap_err());
        assert!(
            !repo_root(&verbatim)
                .unwrap()
                .to_string_lossy()
                .starts_with(r"\\?\")
        );
    }

    #[test]
    fn a_share_path_loses_its_verbatim_prefix_where_the_plain_one_names_the_same_file() {
        let plain = |p: &str| plain_path(Path::new(p)).to_str().unwrap().to_owned();
        let long = format!(r"\\?\UNC\server\share\{}", "d".repeat(250));

        assert_eq!(plain(r"\\?\UNC\server\share\proj"), r"\\server\share\proj");
        assert_eq!(plain(r"\\?\C:\work\proj"), r"C:\work\proj");
        assert_eq!(
            plain(r"\\?\UNC\server\share\CON"),
            r"\\?\UNC\server\share\CON"
        );
        assert_eq!(
            plain(r"\\?\UNC\server\share\proj."),
            r"\\?\UNC\server\share\proj."
        );
        assert_eq!(plain(&long), long);
    }

    /// Why this machine can't run a test on `repo`, which `share` holds, or None if it can.
    fn share_unusable(share: &Path, repo: &Path) -> Option<String> {
        if let Err(e) = std::fs::read_dir(share) {
            return Some(format!("can't open {}: {e}", share.display()));
        }
        let refused = git(repo, &["rev-parse", "--git-dir"]).err()?.to_string();
        refused.contains("safe.directory").then_some(refused)
    }

    // Needs two things of the machine, and is skipped without either, except in
    // CI, whose runners have both:
    // - The drive's admin share (`\\localhost\C$`), open to the user running the
    //   test. A machine can have it turned off, or closed to all but administrators.
    // - A `safe.directory` in the system or global git config that covers the
    //   share, such as `*`: git refuses a repo on any other share.
    #[test]
    fn git_runs_in_a_repo_reached_through_a_share() {
        let root = tempfile::tempdir().unwrap();
        let repo = dunce::canonicalize(repo_with_origin(root.path())).unwrap();
        let on_drive = repo.to_str().unwrap();
        let (drive, rest) = on_drive.split_once(":").unwrap();
        let share = format!(r"\\localhost\{drive}$");
        let shared = PathBuf::from(format!("{share}{rest}"));
        if let Some(reason) = share_unusable(Path::new(&format!(r"{share}\")), &shared) {
            assert!(std::env::var_os("CI").is_none(), "{reason}");
            eprintln!("skipped: {reason}");
            return;
        }
        let verbatim = shared.canonicalize().unwrap();
        assert!(
            verbatim.to_string_lossy().starts_with(r"\\?\UNC\"),
            "{}",
            verbatim.display()
        );

        let url = super::git(&verbatim, &["remote", "get-url", "origin"]);

        assert!(url.is_ok(), "{:#}", url.unwrap_err());
        let root = repo_root(&shared).unwrap();
        assert!(
            root.to_string_lossy().starts_with(r"\\localhost\"),
            "{}",
            root.display()
        );
    }

    fn s(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn a_clone_reads_paths_past_max_path() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());

        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();

        let longpaths = git(&wt, &["config", "--get", "core.longpaths"]).unwrap();
        assert_eq!(longpaths.trim(), "true");
    }

    /// Opens `file` as a program that doesn't share deleting it does.
    fn hold(file: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(file)
            .unwrap()
    }

    #[test]
    fn a_clone_a_process_holds_is_kept_whole_naming_that_process() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let _held = hold(&wt.join(".git/HEAD"));

        let removal = remove_if_merged(&repo, &wt).unwrap();

        let Removal::Kept(reason) = removal else {
            panic!("removed a held clone");
        };
        // Windows may answer the move with a sharing violation or access denied.
        let holders = match reason.strip_prefix("still in use after 6 tries (") {
            Some(sharing) => sharing,
            None => {
                let (holders, said) = reason.split_once("; Windows said ").expect(&reason);
                assert!(said.ends_with(" after 6 tries"), "{reason}");
                holders
            }
        };
        assert!(
            holders.contains(&format!("(pid {})", std::process::id())),
            "{reason}"
        );
        assert_eq!(current_branch(&wt), "feat/x");
        let siblings = std::fs::read_dir(wt.parent().unwrap()).unwrap().count();
        assert_eq!(siblings, 1, "a removal left something beside the clone");
    }

    #[test]
    fn a_clone_a_process_works_inside_is_kept_naming_that_process() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        std::fs::create_dir(wt.join("src")).unwrap();
        let mut shell = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .current_dir(wt.join("src"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let removal = remove_if_merged(&repo, &wt).unwrap();

        shell.kill().unwrap();
        shell.wait().unwrap();
        let Removal::Kept(reason) = removal else {
            panic!("removed a clone a process works inside");
        };
        assert!(
            reason.contains(&format!("cmd.exe (pid {}) works inside it", shell.id())),
            "{reason}"
        );
        assert_eq!(current_branch(&wt), "feat/x");
    }

    /// Denies everyone making a file or folder in `dir` until dropped.
    struct Unwritable<'a>(&'a Path);

    impl<'a> Unwritable<'a> {
        fn new(dir: &'a Path) -> Self {
            icacls(dir, &["/deny", "*S-1-1-0:(WD,AD)"]);
            Unwritable(dir)
        }
    }

    impl Drop for Unwritable<'_> {
        fn drop(&mut self) {
            icacls(self.0, &["/remove:d", "*S-1-1-0"]);
        }
    }

    fn icacls(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("icacls")
            .arg(dir)
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "icacls {args:?}");
    }

    #[test]
    fn a_clone_in_a_root_it_cant_be_moved_aside_in_is_kept_quoting_the_os_error() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let denied = std::io::Error::from_raw_os_error(5).to_string();

        let removal = {
            let _unwritable = Unwritable::new(wt.parent().unwrap());
            remove_if_merged(&repo, &wt).unwrap()
        };

        let Removal::Kept(reason) = removal else {
            panic!("removed a clone whose root denies writing");
        };
        assert!(reason.starts_with(&denied), "{reason}");
        assert!(!reason.contains("works inside"), "{reason}");
        assert!(!reason.contains("in use"), "{reason}");
        assert_eq!(current_branch(&wt), "feat/x");
    }

    /// The copy of `path` moved aside, the only one there.
    fn copy_left(path: &Path) -> PathBuf {
        let prefix = format!("{}.removing-", path.file_name().unwrap().to_str().unwrap());
        let copies: Vec<PathBuf> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .map(|entry| entry.path())
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        copies[0].clone()
    }

    #[test]
    fn a_gate_is_made_past_a_half_made_clone_that_wont_delete() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let path = worktree_path(&repo, "loopherd-gate-lead-h");
        let making = gate_clone_in_making(&path).unwrap();
        mark_as_clone_of(&making, &repo);
        let sha = head(&repo);

        let gated = {
            let _refused = refuse_copy_deletes();
            merge_with_base(&repo, "loopherd-gate-lead-h", &sha, None).unwrap()
        };

        assert_eq!(head(&gated.path), sha);
        let moved = format!(
            "{} was moved to {}",
            making.display(),
            copy_left(&making).display()
        );
        assert_eq!(gated.left.len(), 1, "{:?}", gated.left);
        assert!(gated.left[0].starts_with(&moved), "{:?}", gated.left);

        let next = merge_with_base(&repo, "loopherd-gate-lead-h", &sha, None).unwrap();
        assert_eq!(next.left, Vec::<String>::new());
        let left = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "the next gate left the copy");
    }

    #[test]
    fn a_release_that_fails_after_moving_a_clone_aside_still_names_the_copy_left() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        git_in(&repo, &["branch", "--no-track", "feat/x", "origin/main"]);
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let Plan::Clear(clearing) =
            plan_clear(&repo, Some(&wt), Some("feat/x"), Fate::Clear, &|_| None).unwrap()
        else {
            panic!("expected a clear plan");
        };
        commit(&repo, "after the plan");
        git_in(&repo, &["branch", "--force", "feat/x", "HEAD"]);

        let err = {
            let _refused = refuse_copy_deletes();
            clearing.remove_local().unwrap_err()
        };

        let err = format!("{err:#}");
        assert!(err.contains(copy_left(&wt).to_str().unwrap()), "{err}");
        assert!(err.contains("feat/x"), "{err}");
        assert!(has_local_branch(&repo, "feat/x"));
    }

    #[test]
    fn a_clone_let_go_of_while_removal_waits_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_worktree(&repo, "feat/x", None).unwrap();
        let held = hold(&wt.join(".git/HEAD"));
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1000));
            drop(held);
        });

        let removal = remove_if_merged(&repo, &wt).unwrap();

        letting_go.join().unwrap();
        assert_eq!(removal, Removal::Removed);
        assert!(!wt.exists());
        assert_eq!(std::fs::read_dir(wt.parent().unwrap()).unwrap().count(), 0);
    }

    #[test]
    fn a_clone_whose_fsmonitor_daemon_runs_is_removed_reading_none_of_its_config() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let wt = ensure_detached_clone(&repo, "groom-h").unwrap();
        git_in(&wt, &["fsmonitor--daemon", "start"]);
        git_in(&wt, &["config", "extensions.worktreeConfig", "true"]);
        std::fs::write(wt.join(".git/config.worktree"), "[unclosed\n").unwrap();

        let removal = remove_if_merged(&repo, &wt).unwrap();

        assert_eq!(removal, Removal::Removed);
        assert!(!wt.exists());
    }

    /// sha256 of the asset the LFS test stores, `a large asset\n`.
    const ASSET_OID: &str = "7542321c4048ee487cb90ff3a97cdbe5037fe1261a52951bb1cc4e01c0460620";

    /// git-lfs's last log and the files under origin's LFS store, for a failed run.
    fn lfs_diagnostics(repo: &Path, origin: &Path) -> String {
        let log = git(repo, &["lfs", "logs", "last"]).unwrap_or_else(|e| format!("{e:#}"));
        let mut stored = Vec::new();
        let mut dirs = vec![origin.join("lfs")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(entry.path());
                } else {
                    stored.push(entry.path().display().to_string());
                }
            }
        }
        format!("origin's lfs store: {stored:?}\ngit lfs logs last:\n{log}")
    }

    #[test]
    fn in_an_lfs_repo_clones_download_nothing_the_main_checkout_fetched() {
        let root = tempfile::tempdir().unwrap();
        let (origin, seed, repo) = (
            root.path().join("origin.git"),
            root.path().join("seed"),
            root.path().join("proj/proj"),
        );
        git(
            root.path(),
            &["init", "--quiet", "--bare", "-b", "main", s(&origin)],
        )
        .unwrap();
        git(root.path(), &["init", "--quiet", "-b", "main", s(&seed)]).unwrap();
        std::fs::write(
            seed.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(seed.join("asset.bin"), "a large asset\n").unwrap();
        git(&seed, &["add", "."]).unwrap();
        commit(&seed, "asset");
        assert!(
            git(&seed, &["cat-file", "-p", "HEAD:asset.bin"])
                .unwrap()
                .starts_with("version https://git-lfs"),
            "git-lfs filter not installed on this runner"
        );
        git(&seed, &["remote", "add", "origin", s(&origin)]).unwrap();
        git(&seed, &["push", "--quiet", "origin", "main"]).unwrap();
        // Where git-lfs reads a local origin's objects; set by hand, since
        // `git` runs no pre-push hook to upload it.
        let stored = origin.join("lfs/objects/75/42").join(ASSET_OID);
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, "a large asset\n").unwrap();
        std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
        let main_clone = Command::new("git")
            .args(["clone", "--quiet", s(&origin), s(&repo)])
            .output()
            .unwrap();
        assert!(
            main_clone.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&main_clone.stderr),
            lfs_diagnostics(&repo, &origin)
        );
        // From here a download would fail. git-lfs can't be shown fetching into
        // the shared store from a local origin: it takes the clone's GIT_DIR
        // as the remote's.
        std::fs::remove_dir_all(origin.join("lfs")).unwrap();

        let first = ensure_worktree(&repo, "feat/first", None).unwrap();
        let second = ensure_worktree(&repo, "feat/second", None).unwrap();

        for clone in [&first, &second] {
            assert_eq!(
                std::fs::read_to_string(clone.join("asset.bin")).unwrap(),
                "a large asset\n"
            );
        }
        let storage = git(&second, &["config", "--get", "lfs.storage"]).unwrap();
        assert!(
            same_dir(Path::new(storage.trim()), &repo.join(".git/lfs")),
            "{storage}"
        );
    }
}
