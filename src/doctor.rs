//! `loopherd doctor`: whether this machine's loopherd install, herdr, config,
//! herd files and state are sound. It only reads, and names the command that
//! fixes each problem.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use anyhow::{Context, Result, bail};

use crate::authority::{Authority, EmbeddedAuthority, Paused};
use crate::broker::FileId;
use crate::herd::Paths;
use crate::herd::{MergeGuard, Switches};
use crate::herdr::{Agent, Herdr, Server};
use crate::ledger::AgentRecord;
use crate::merge_guard::{DEFAULT_BRANCH_RULESET, FORCE_PUSH_RULESET};
use crate::pane_sight::PaneSight;
use crate::pause::Reading;
use crate::process::Procs;
use crate::report::{Mailboxes, local, unreadable_fix};
use crate::sandbox::{SandboxMode, Sockets, Unavailable};
use crate::share::Running;
use crate::trust::Trusted;
use crate::worker_sandbox::WorkerSandbox;
use crate::worktree::remove_linked_worktree_command;
use serde_json::Value;

/// What the install checks read, gathered by the caller.
pub struct Install {
    pub settings: PathBuf,
    /// The settings file came from `--settings`, so each fix names it too.
    pub settings_given: bool,
    pub pane_label: bool,
    /// The `loopherd` a shell finds on PATH.
    pub on_path: Option<PathBuf>,
    pub running: PathBuf,
    /// What [`probe_sandboxes`] found.
    pub sandboxes: Vec<SandboxProbe>,
    /// WSL2 lets this machine run Windows programs.
    pub wsl_interop: bool,
    /// This is native Windows, where Claude Code has no sandbox to probe.
    pub native_windows: bool,
    /// This is macOS, where a lead's sandbox keeps `gh` from checking certificates.
    pub macos: bool,
    /// Whether Windows lets programs use paths over `MAX_PATH`
    /// (`LongPathsEnabled`); `None` off Windows, or when unreadable.
    pub long_paths: Option<bool>,
    /// Where Git Bash is, or why it wasn't found; `None` off Windows, which needs none.
    pub git_bash: Option<Result<PathBuf, crate::shell::NoGitBash>>,
    /// Finds herdr's desktop app and herdr-core, which a missing herdr CLI is
    /// easily mistaken for; see [`herdr_lookalikes`]. Called only when herdr is
    /// missing, as a dead network dir on PATH can stall the probe.
    pub herdr_lookalikes: Box<dyn Fn() -> Vec<PathBuf>>,
    /// Finds the herdr CLI where a shell doesn't look; see [`herdr_off_path`].
    /// Called only when herdr is missing.
    pub herdr_off_path: Box<dyn Fn() -> Option<PathBuf>>,
    /// Where `install-hook` puts the skill for these settings; `None` without `HOME`.
    pub skill: Option<crate::skill::Layout>,
    /// The lead whose broker runs this doctor, as an `after_merge` of its feed.
    pub in_broker_of: Option<String>,
    /// How long a broker not yet on the loopherd on PATH gets to move onto it.
    pub broker_move_grace: Duration,
    /// Asks for the latest release's tag; `None` keeps doctor offline.
    pub latest_release: Option<Box<dyn Fn() -> Result<String>>>,
}

/// One answer on whether Claude Code's sandbox can start here, and whether it
/// keeps Unix sockets closed when it does.
#[derive(Debug, PartialEq, Eq)]
pub struct SandboxProbe {
    /// The repo it speaks for; `None` when it speaks for every herd.
    pub repo: Option<PathBuf>,
    pub found: Result<Sockets, Unavailable>,
}

impl SandboxProbe {
    fn check_name(&self) -> String {
        match &self.repo {
            Some(repo) => format!("sandbox {}", repo.display()),
            None => "sandbox".into(),
        }
    }

    fn herds(&self, paths: &Paths) -> Vec<String> {
        let mut herds = paths.definitions.names().unwrap_or_default();
        if let Some(repo) = &self.repo {
            herds.retain(|herd| {
                crate::herd::repo(paths, herd).is_ok_and(|r| crate::worktree::same_dir(&r, repo))
            });
        }
        herds
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// Worth knowing, never a problem; shown without `--verbose`, not counted.
    Info,
    Warning,
    Failure,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

/// The oldest herdr loopherd is tested against.
pub const MIN_HERDR: &str = "0.9.5";

/// Where the config, herd and state checks read, gathered by the caller.
pub struct Setup {
    pub paths: Paths,
    pub authority: EmbeddedAuthority,
}

/// Every check, the herd, repo and state ones only for `herd` when given.
/// `setup` is `Err` when config and state can't be found; then they warn.
/// Fails when `herd` has no herd file.
pub fn checks(
    install: &Install,
    setup: &Result<Setup>,
    herd: Option<&str>,
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    logins: &dyn Logins,
    tokens: &dyn ExpiringTokens,
) -> Result<Vec<Check>> {
    if let (Some(herd), Ok(setup)) = (herd, setup) {
        crate::herd::require(&setup.paths, herd)?;
    }
    let mut checks = hook_checks(install);
    checks.extend(skill_check(install));
    checks.push(running_binary(install));
    checks.push(claude_login_check(
        logins,
        setup.as_ref().ok().map(|s| &s.paths),
    ));
    checks.extend(sandbox_checks(install, setup));
    checks.extend(install.git_bash.as_ref().map(git_bash_check));
    checks.extend(release_check(install, setup));
    if install.long_paths == Some(false) {
        checks.push(long_paths_off());
    }
    let (herdr_checks, first, here, retire_from) = herdr_checks(herdr, install);
    checks.extend(herdr_checks);
    match setup {
        Ok(setup) => {
            checks.extend(config_checks(&setup.paths, install));
            checks.extend(trust_checks(&setup.paths));
            checks.extend(checkout_trust_checks(&setup.paths, herd));
            checks.extend(github_login_checks(&setup.paths, herd, logins));
            // An unreadable ledger fails in state_checks.
            let ledger = setup.authority.ledger().entries().ok();
            let unretired: Vec<&AgentRecord> = (ledger.iter().flat_map(|l| l.values()))
                .filter(|r| !r.retired && herd.is_none_or(|h| r.herd.as_deref() == Some(h)))
                .collect();
            let listed = (first.is_none() && !unretired.is_empty())
                .then(|| listed_agents(herdr, &unretired));
            let runs = Runs {
                ledger: ledger.as_ref(),
                procs,
                here: here.as_deref(),
                agents: listed.as_ref().and_then(|l| l.as_deref().ok()),
                herdr,
            };
            checks.extend(herd_checks(&setup.paths, herd, &runs));
            checks.extend(upgrade_checks(&setup.paths, herd));
            match install.native_windows {
                true => checks.extend(worktree_root_checks(&setup.paths, herd)),
                false => {
                    checks.extend(unix_socket_checks(install, &setup.paths, herd));
                    checks.extend(weaker_network_checks(install, &setup.paths, herd));
                }
            }
            checks.extend(state_checks(
                setup,
                herd,
                listed.as_ref(),
                &runs,
                RetireFrom {
                    socket: retire_from.as_deref(),
                    first,
                },
                &BrokersOwn::of(install),
            ));
            // A lead there has no sandbox, so its own gh renews.
            if !install.native_windows {
                checks.extend(expiring_token_checks(
                    setup,
                    herd,
                    retire_from.as_deref(),
                    procs,
                    tokens,
                ));
            }
        }
        Err(e) if herd.is_some() => bail!("can't find herd files: {e:#}"),
        Err(e) => {
            let (problem, fix) = match e.downcast_ref::<crate::dirs::Unset>() {
                Some(unset) => (unset.problem(), unset.fix()),
                None => (format!("{e:#}"), "set HOME".into()),
            };
            checks.push(Check {
                name: "config and state".into(),
                status: Status::Warning,
                detail: format!("not checked: {problem}"),
                fix: Some(fix),
            });
        }
    }
    Ok(checks)
}

/// The install and herdr checks alone, which `init` runs before it asks anything.
pub fn install_checks(install: &Install, herdr: &dyn Herdr) -> Vec<Check> {
    let mut checks = hook_checks(install);
    checks.extend(skill_check(install));
    checks.push(running_binary(install));
    checks.extend(install.git_bash.as_ref().map(git_bash_check));
    checks.extend(herdr_checks(herdr, install).0);
    checks
}

/// Only ever warns, and says nothing when the lookup fails or a version can't
/// be parsed, so an offline doctor stays clean. Skipped with
/// `LOOPHERD_DOCTOR_OFFLINE` set, which leaves `latest_release` unset, and on
/// native Windows, where `update` can't run. Also skipped with
/// `doctor.release_check = false`, and when the config or state dir can't be
/// found or config.toml can't be read or parsed, since it may opt out; a
/// missing config.toml doesn't skip it. `RELEASE_CHECK_SILENCES` in
/// tests/docs.rs holds the help and docs to this list.
fn release_check(install: &Install, setup: &Result<Setup>) -> Option<Check> {
    let lookup = install.latest_release.as_ref()?;
    let config = crate::herd::config_file(&setup.as_ref().ok()?.paths);
    if install.native_windows || !crate::config::release_check(&config) {
        return None;
    }
    let latest = lookup().ok()?;
    let ours = env!("CARGO_PKG_VERSION");
    let (theirs, mine) = (numbers(latest.trim_start_matches('v'))?, numbers(ours)?);
    Some(match theirs > mine {
        true => warning(
            "release",
            format!("loopherd {latest} is out, this is {ours}"),
            // `update` names the command for how the plugin was installed, if it's behind.
            "loopherd update, then any herdr plugin command it prints".into(),
        ),
        false => ok("release", format!("{ours}, latest release {latest}")),
    })
}

fn git_bash_check(found: &Result<PathBuf, crate::shell::NoGitBash>) -> Check {
    match found {
        Ok(bash) => match crate::shell::run_instead_of(bash) {
            Some(exe) => warning(
                "git bash",
                format!(
                    "CLAUDE_CODE_GIT_BASH_PATH is {}, but Windows runs {} instead",
                    bash.display(),
                    exe.display()
                ),
                crate::shell::FIX_SETTING.into(),
            ),
            None => ok("git bash", bash.display().to_string()),
        },
        Err(missing) => failure("git bash", missing.why.clone(), missing.remedy.into()),
    }
}

fn long_paths_off() -> Check {
    warning(
        "long paths",
        "Windows refuses paths over 260 characters (LongPathsEnabled is 0), which a member's \
         clone can reach"
            .into(),
        r"set HKLM\SYSTEM\CurrentControlSet\Control\FileSystem\LongPathsEnabled to 1 (as an administrator), then restart herdr"
            .into(),
    )
}

/// The longest worktrees root, in characters, doctor lets pass on Windows:
/// a member's folder (about 40) and the repo's own deepest paths must fit
/// under the 260 that MSVC, Unreal's build tools and Git Bash still keep.
const LONG_WORKTREES_ROOT: usize = 80;

/// Warns about each herd whose members' clones would sit under a long root.
fn worktree_root_checks(paths: &Paths, only: Option<&str>) -> Vec<Check> {
    let herds = match only {
        Some(herd) => vec![herd.to_string()],
        // Unlistable herd files already failed in herd_checks.
        None => paths.definitions.names().unwrap_or_default(),
    };
    herds
        .into_iter()
        .filter_map(|herd| {
            let repo = crate::herd::checked_repo(paths, &herd).ok()?;
            let slot = crate::worktree::worktree_path(&repo, "member");
            let root = slot.parent()?.display().to_string();
            let length = root.chars().count();
            (length > LONG_WORKTREES_ROOT).then(|| {
                warning(
                    &format!("herd {herd} worktrees"),
                    format!(
                        "{root} is {length} characters, over {LONG_WORKTREES_ROOT}: its \
                         members' clones sit under it, and Windows tools such as MSVC, \
                         Unreal's build tools and Git Bash stop at 260"
                    ),
                    format!(
                        "move the repo to a shorter path, then loopherd herd set {herd} repo \
                         '\"<path>\"'"
                    ),
                )
            })
        })
        .collect()
}

/// Probes the sandbox from the repo of `herd`, or without one from each repo
/// the herds live in, so each meets the `claude` its repo pins. A missing repo
/// is left out while another is there, since none of its leads can start.
pub fn probe_sandboxes(
    setup: &Result<Setup>,
    herd: Option<&str>,
    probe: crate::sandbox::Probe,
) -> Vec<SandboxProbe> {
    let repos = match setup {
        Ok(setup) => herd_repos(&setup.paths, herd),
        Err(_) => vec![],
    };
    let several = repos.len() > 1;
    if repos.is_empty() {
        return vec![SandboxProbe {
            repo: None,
            found: probe(&crate::dirs::lasting(crate::dirs::env)),
        }];
    }
    repos
        .into_iter()
        .map(|repo| SandboxProbe {
            found: probe(&repo),
            repo: several.then_some(repo),
        })
        .collect()
}

/// The distinct repos on this machine of `herd`, or of every herd. One reached
/// by several paths, such as a symlink to it, keeps the first in path order.
fn herd_repos(paths: &Paths, herd: Option<&str>) -> Vec<PathBuf> {
    let herds = match herd {
        Some(herd) => vec![herd.to_string()],
        None => paths.definitions.names().unwrap_or_default(),
    };
    let named: BTreeSet<PathBuf> = herds
        .iter()
        .filter_map(|herd| crate::herd::repo(paths, herd).ok())
        .filter(|repo| crate::dirs::runs_commands(repo))
        .collect();
    let mut repos: Vec<PathBuf> = vec![];
    for repo in named {
        if !repos
            .iter()
            .any(|kept| crate::worktree::same_dir(kept, &repo))
        {
            repos.push(repo);
        }
    }
    repos
}

fn sandbox_checks(install: &Install, setup: &Result<Setup>) -> Vec<Check> {
    if install.native_windows {
        return vec![no_windows_sandbox_check(setup)];
    }
    install
        .sandboxes
        .iter()
        .map(|probe| sandbox_check(probe, setup))
        .collect()
}

fn has_lead(paths: &Paths, herds: &[String]) -> bool {
    herds
        .iter()
        .any(|herd| crate::herd::lead_sandbox(paths, herd).is_ok())
}

fn no_windows_sandbox_check(setup: &Result<Setup>) -> Check {
    let any_lead = |paths: &Paths| {
        paths
            .definitions
            .names()
            .is_ok_and(|herds| has_lead(paths, &herds))
    };
    let detail = match setup {
        Ok(setup) if any_lead(&setup.paths) => {
            "no Claude Code sandbox on native Windows; leads and members run with your \
             credentials and reach herdr's pipe"
        }
        _ => "no Claude Code sandbox on native Windows; members run with your credentials",
    };
    Check {
        name: "sandbox".into(),
        status: Status::Info,
        detail: detail.into(),
        fix: None,
    }
}

/// Fails only while a herd the probe speaks for has a lead to run in the
/// sandbox, or, for a filter that can't block Unix sockets, a lead it would
/// refuse.
fn sandbox_check(probe: &SandboxProbe, setup: &Result<Setup>) -> Check {
    let name = &probe.check_name();
    let (why, fix) = match &probe.found {
        Ok(Sockets::Blocked) => return ok(name, "can start".into()),
        Ok(Sockets::Open(unavailable)) => return sockets_check(probe, unavailable, setup),
        Err(Unavailable { why, fix }) => (why, fix),
    };
    let detail = format!("can't start: {why}");
    match setup {
        Ok(setup) if !has_lead(&setup.paths, &probe.herds(&setup.paths)) => {
            let whose = match probe.repo {
                Some(_) => "no herd on this repo",
                None => "no herd",
            };
            warning(
                name,
                format!("{detail}; {whose} has a lead to run in it yet"),
                fix.clone(),
            )
        }
        _ => failure(name, detail, fix.clone()),
    }
}

fn sockets_check(probe: &SandboxProbe, open: &Unavailable, setup: &Result<Setup>) -> Check {
    use crate::sandbox::WhenLoosened;
    let refused = |paths: &Paths| {
        probe.herds(paths).iter().any(|herd| {
            crate::herd::lead_sandbox(paths, herd).is_ok()
                && !crate::sandbox::sockets_open(paths, herd).unwrap_or(false)
                && crate::sandbox::when_loosened(paths, herd)
                    .is_ok_and(|when| when != WhenLoosened::Warn)
        })
    };
    let name = &probe.check_name();
    let detail = format!("can't block Unix sockets: {}", open.why);
    match setup {
        Ok(setup) if !refused(&setup.paths) => warning(name, detail, open.fix.clone()),
        _ => failure(name, detail, open.fix.clone()),
    }
}

/// A running lead without its sandbox, by `prefer` or from before it had one.
pub(crate) fn lead_sandbox_check(paths: &Paths, lead: &AgentRecord) -> Option<Check> {
    let started_with_it =
        crate::sandbox::launched_with_settings(paths, &lead.name, &lead.claude_args);
    // The sandbox fact says the rest: Windows has no sandbox to resume a lead in.
    if paths.native_windows {
        return (!started_with_it).then(|| {
            warning(
                &format!("lead {}", lead.name),
                crate::sandbox::without_settings_warning(&lead.name),
                format!(
                    "quit its Claude and run loopherd revive --name {}",
                    lead.name
                ),
            )
        });
    }
    let why = match &lead.unsandboxed {
        Some(why) => why.as_str(),
        None if started_with_it => {
            let why = lead.sockets_unblocked.as_deref()?;
            return Some(warning(
                &format!("lead {}", lead.name),
                crate::sandbox::sockets_unblocked_warning(&lead.name, why),
                format!(
                    "fix the sandbox check's cause, then quit its Claude and run loopherd \
                     revive --name {}",
                    lead.name
                ),
            ));
        }
        None => "it was started without its sandbox",
    };
    Some(warning(
        &format!("lead {}", lead.name),
        crate::sandbox::hook_only_warning(&lead.name, why),
        format!(
            "quit its Claude and run loopherd revive --name {}",
            lead.name
        ),
    ))
}

/// A lead whose live Claude runs without a flag loopherd passes a lead, as a
/// Claude Code relaunch of it as a bare `--resume` does.
fn lead_launch_check(paths: &Paths, runs: &Runs, lead: &AgentRecord) -> Option<Check> {
    let name = &lead.name;
    let check = format!("lead {name} launch");
    let unchecked = format!("{name}'s command line isn't checked");
    let Some(process) = crate::process::live(runs.procs, lead.process) else {
        let (why, fix) = unjudged_lead(runs, lead)?;
        return Some(warning(&check, format!("{unchecked}: {why}"), fix));
    };
    let Some(args) = runs.procs.cmdline(process.pid) else {
        return Some(warning(
            &check,
            format!(
                "{unchecked}: doctor can't read its Claude's, pid {}",
                process.pid
            ),
            "run loopherd doctor as the user its Claude runs as".into(),
        ));
    };
    let missing = crate::sandbox::missing_launch_flags(paths, name, &args);
    let (last, rest) = missing.split_last()?;
    let flags = match rest {
        [] => last.clone(),
        _ => format!("{} and {last}", rest.join(", ")),
    };
    let lacks = |flag: &str| missing.iter().any(|m| m.split(' ').next() == Some(flag));
    let mut lost = vec![];
    if lacks("--settings") {
        lost.push("its settings' denies don't hold");
    }
    match (lacks("--strict-mcp-config"), lacks("--mcp-config")) {
        (true, _) => lost.push("it reaches every MCP server you configure"),
        (false, true) => lost.push("its herd's MCP servers aren't loaded"),
        (false, false) => {}
    }
    Some(failure(
        &check,
        format!(
            "{name}'s Claude, pid {}, runs without {flags}, so {}",
            process.pid,
            lost.join(" and ")
        ),
        format!("quit its Claude, then run loopherd revive --name {name}"),
    ))
}

/// Why the command line of `lead`, with no live claimed Claude, isn't judged,
/// and the fix; `None` when no Claude of it runs, or it is on another herdr.
fn unjudged_lead(runs: &Runs, lead: &AgentRecord) -> Option<(String, String)> {
    let name = &lead.name;
    // With herdr's socket unknown, any lead may be this herdr's.
    if runs.here.is_some() && elsewhere(runs.here, lead) {
        return None;
    }
    let Some(agents) = runs.agents else {
        return Some((
            "doctor can't tell whether it runs, since herdr's agents can't be listed and no live \
             Claude is claimed for it"
                .into(),
            "once herdr answers, run loopherd doctor from your own shell".into(),
        ));
    };
    if elsewhere(runs.here, lead) {
        return None;
    }
    let agent = crate::matching::live_agent(lead, agents)?;
    let why = match (runs.pane(agent), lead.process) {
        (PaneSight::NoRuntime, _) => return None,
        (PaneSight::Hidden, _) => {
            return Some((
                "herdr lists it running, but doctor can't see its Claude from here, as inside a \
                 lead's sandbox"
                    .into(),
                "run loopherd doctor from your own shell".into(),
            ));
        }
        // Whatever its pane runs, no hook has claimed it, and a revive gets it claimed.
        (_, None) => "no Claude process is claimed for it".to_string(),
        (PaneSight::Shown(foreground), Some(p)) if !foreground.is_empty() => {
            let runs_claude = |&pid: &u32| crate::process::runs_claude(runs.procs, pid);
            if !foreground.iter().any(runs_claude) {
                return None;
            }
            format!(
                "its claimed Claude, pid {}, has ended and another runs in its pane",
                p.pid
            )
        }
        // A pane at its prompt lists its shell, so one listing nothing wasn't read.
        (PaneSight::Shown(_) | PaneSight::Unread, Some(p)) => {
            return Some((
                format!(
                    "herdr lists it running, but its claimed Claude, pid {}, isn't seen from \
                     here, and herdr didn't say what its pane runs",
                    p.pid
                ),
                "run loopherd doctor again from your own shell".into(),
            ));
        }
    };
    Some((
        format!("herdr lists it running, but {why}"),
        format!(
            "quit its Claude, then run loopherd revive --name {name}, so its hook claims the new \
             one"
        ),
    ))
}

/// A running worker without the sandbox its herd's `[worker]` turns on.
fn worker_sandbox_check(paths: &Paths, procs: &dyn Procs, worker: &AgentRecord) -> Option<Check> {
    let name = &worker.name;
    let (why, _, _) = match crate::worker_sandbox::running_unsandboxed(paths, procs, worker) {
        Ok(running) => running?,
        Err(e) => {
            return Some(warning(
                &format!("worker {name}"),
                format!("its sandbox isn't checked: {e:#}"),
                "fix that, then run loopherd doctor again".into(),
            ));
        }
    };
    Some(warning(
        &format!("worker {name}"),
        format!("{name} runs unsandboxed ({why})"),
        format!("quit its Claude and run loopherd revive --name {name}"),
    ))
}

/// A worker whose sandbox an older loopherd wrote, so it doesn't hide a
/// paired machine's token. A lead's is compared with what it would get now.
fn worker_reads_token_check(paths: &Paths, worker: &AgentRecord) -> Option<Check> {
    let name = &worker.name;
    let file = crate::worker_sandbox::settings_file(paths, name);
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    let sandboxed = !settings["sandbox"].is_null();
    (sandboxed && crate::sandbox::reads_token(&settings, paths.config_dir())).then(|| {
        warning(
            &format!("worker {name}"),
            format!(
                "{name}'s sandbox was written by an older loopherd and doesn't hide this \
                 machine's authority token"
            ),
            format!("quit its Claude and run loopherd revive --name {name}"),
        )
    })
}

/// A worker under a `lead-*` name whose kept `.lead.json` revive would resume
/// it as. `add` refuses such names now; a bare `spawn` still takes one.
fn lead_named_worker_check(paths: &Paths, worker: &AgentRecord, from: RetireFrom) -> Option<Check> {
    let name = &worker.name;
    let why = match crate::sandbox::Lead::kept(paths, name) {
        Ok(None) => return None,
        Ok(Some(_)) => format!(
            "{name} is a worker under a lead's name, which revive would resume as lead {name} \
             from the kept {name}.lead.json"
        ),
        Err(e) => format!(
            "{name} is a worker under a lead's name, and revive fails on it, since the kept \
             {name}.lead.json under that name doesn't load: {e:#}"
        ),
    };
    Some(warning(
        &format!("worker {name}"),
        why,
        retire_and_rename(paths, worker, from),
    ))
}

/// A `member` whose role is from another loopherd version and whose kept
/// `.lead.json` doesn't load, so revive can't tell whether its ledger entry
/// may stand in for it; the release that recorded it can.
fn unknown_role_check(paths: &Paths, member: &AgentRecord) -> Option<Check> {
    let name = &member.name;
    let e = crate::sandbox::Lead::kept(paths, name).err()?;
    Some(warning(
        &format!("member {name}"),
        format!(
            "the ledger records {name} with a role this loopherd doesn't know, and revive fails \
             on it, since its kept {name}.lead.json doesn't load: {e:#}"
        ),
        format!(
            "quit its Claude, then run loopherd revive --name {name} from the release that \
             recorded it"
        ),
    ))
}

/// A member named as a shepherd is, from before `spawn` reserved `shepherd-*`.
fn shepherd_named_member_check(
    paths: &Paths,
    member: &AgentRecord,
    from: RetireFrom,
) -> Option<Check> {
    let name = &member.name;
    crate::context::is_shepherd(name).then(|| {
        warning(
            &format!("member {name}"),
            format!(
                "{name} is a member under a shepherd's name, so while it runs it counts as that \
                 live shepherd, and neither its lead nor loopherd tell can reach it"
            ),
            retire_and_rename(paths, member, from),
        )
    })
}

/// The fix for a `member` whose name is kept for another role.
fn retire_and_rename(paths: &Paths, member: &AgentRecord, from: RetireFrom) -> String {
    let name = &member.name;
    // A bare `spawn` keeps no member file, so retire has none to remove.
    let has_files = crate::worker_sandbox::member_file(paths, name).is_file();
    let elsewhere = elsewhere(from.socket, member);
    let retire = match &member.socket {
        Some(there) if elsewhere => {
            let files_go = match has_files {
                true => {
                    ", since only that herdr sees its tab close and lets retire remove its \
                     sandbox files,"
                }
                false => "",
            };
            format!("{name} in herdr session {}{files_go}", there.display())
        }
        _ => match has_files {
            true => format!("{name}, whose sandbox files go once its tab is closed,"),
            false => name.to_string(),
        },
    };
    let first = match from.first {
        Some(first) if !elsewhere => format!("{first}, then "),
        _ => "quit its Claude, ".into(),
    };
    format!("{first}run loopherd retire --close {retire} and start it again under another name")
}

/// Kept worker records under a `lead-*` name, which make `calling_lead` skip
/// that lead's settings. Only herd `only`'s lead's, when given. Each fix
/// follows what `ledger` holds under the name, and the herdr retire runs `from`.
fn lead_named_member_files(
    paths: &Paths,
    ledger: &BTreeMap<String, AgentRecord>,
    only: Option<&str>,
    from: RetireFrom,
) -> Vec<Check> {
    let Ok(entries) = std::fs::read_dir(paths.config_dir().join("sandbox")) else {
        return vec![];
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| {
            let file = entry.ok()?.file_name();
            let name = file.to_str()?.strip_suffix(".member.json")?;
            name.starts_with("lead-").then(|| name.to_string())
        })
        .filter(|name| {
            only.is_none_or(|herd| crate::lead::lead_name(herd).ok().as_ref() == Some(name))
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let file = crate::worker_sandbox::member_file(paths, &name);
            let check = |why: String, fix: String| warning(&format!("sandbox {name}"), why, fix);
            // Retire removes the files only once its herdr sees the tab closed.
            let retire = |record: &AgentRecord, first: &str| match &record.socket {
                Some(there) if elsewhere(from.socket, record) => format!(
                    "{first}run loopherd retire --close {name} in herdr session {}, since only \
                     that herdr sees its tab close and lets retire remove its member, settings \
                     and MCP files",
                    there.display()
                ),
                _ => {
                    let first = match from.first {
                        Some(herdr_first) => format!("{herdr_first}, then "),
                        None => first.to_string(),
                    };
                    format!(
                        "{first}run loopherd retire --close {name}; its member, settings and MCP \
                         files go once its tab is closed"
                    )
                }
            };
            match ledger.get(&name) {
                Some(record) if record.is_lead() && record.retired => check(
                    format!(
                        "{} keeps a worker under retired lead {name}'s name",
                        file.display()
                    ),
                    retire(record, ""),
                ),
                Some(record) if record.is_lead() => check(
                    format!(
                        "{} keeps a worker under lead {name}'s name, so loopherd doesn't know \
                         lead {name} by its settings",
                        file.display()
                    ),
                    format!("delete it, then quit lead {name}'s Claude and run loopherd revive --name {name}"),
                ),
                Some(record) if !record.retired && record.may_be_lead() => check(
                    format!(
                        "{} keeps a worker under the lead name {name}, which the ledger records \
                         with a role this loopherd doesn't know, so it can't tell whether the \
                         file hides a lead's settings",
                        file.display()
                    ),
                    format!("run loopherd doctor from the release that recorded {name}"),
                ),
                Some(record) => check(
                    format!(
                        "{} is worker {name}'s kept record, under a lead's name",
                        file.display()
                    ),
                    retire(record, "quit its Claude if it still runs, then "),
                ),
                None => check(
                    format!(
                        "{} keeps a worker under the lead name {name}, and the ledger holds no \
                         member {name}, so it is stale",
                        file.display()
                    ),
                    format!(
                        "once no worker named {name} runs, delete it and the {name}.json and \
                         {name}.mcp.json beside it"
                    ),
                ),
            }
        })
        .collect()
}

/// A lead whose launch record keeps no `PATH`, so its watch and broker run
/// under whatever `PATH` they inherit.
fn lead_path_check(paths: &Paths, lead: &str) -> Option<Check> {
    let kept = crate::sandbox::Lead::kept(paths, lead).ok()??;
    kept.path.is_none_or(|path| path.is_empty()).then(|| {
        warning(
            &format!("lead {lead}"),
            format!(
                "{lead}'s launch record keeps no PATH, so its watch and broker run gh, git \
                 and its herd's checks from whatever PATH they inherit; a launch records \
                 none when its PATH is unset or holds only dirs a lead could write"
            ),
            format!(
                "quit its Claude and run loopherd revive --name {lead} from a shell whose PATH \
                 holds a dir outside the temp dir, world-writable dirs, the lead's worktree \
                 and the state dir"
            ),
        )
    })
}

/// A lead started before D237 still in a linked worktree, where its sandbox's
/// `config.lock` placeholder lands in the main checkout's shared `.git`.
fn linked_worktree_lead_check(lead: &AgentRecord) -> Option<Check> {
    let tree = lead.worktree.as_deref()?;
    if !tree.join(".git").is_file() {
        return None;
    }
    let name = &lead.name;
    let herd = lead.herd.as_deref()?;
    Some(warning(
        &format!("lead {name}"),
        format!(
            "{name} works in {}, a linked worktree of its herd's main checkout, so its \
             sandbox's read-only .git/config.lock is the main checkout's and blocks every git \
             config write there while it runs: git push -u sets no upstream, git branch -d \
             leaves its config, git config and git remote add fail; deleting the lock lasts \
             only until its next sandboxed command",
            tree.display()
        ),
        format!(
            "once it has handed off and finished, run loopherd retire --force --close {name}, \
             then loopherd lead {herd}, which starts it in its own clone; if the retire keeps \
             the worktree, save any untracked files, changes or commits in it you want to keep \
             and run {} before loopherd lead",
            remove_linked_worktree_command(&lead.repo, tree)
        ),
    ))
}

/// Whether Claude and gh are signed in. The real one runs their CLIs; tests fake it.
pub trait Logins {
    fn claude_logged_in(&self) -> Result<bool>;
    /// The github.com logins gh holds.
    fn gh_logins(&self) -> Result<Vec<String>>;
}

pub struct CliLogins;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

impl Logins for CliLogins {
    fn claude_logged_in(&self) -> Result<bool> {
        let mut claude = Command::new("claude");
        claude.args(["auth", "status"]);
        let output = crate::shell::run_tree_within(&mut claude, LOGIN_TIMEOUT)?
            .context("claude auth status timed out")?;
        let status: Value =
            serde_json::from_slice(&output.stdout).context("claude auth status printed no JSON")?;
        Ok(status["loggedIn"] == Value::Bool(true))
    }

    fn gh_logins(&self) -> Result<Vec<String>> {
        crate::init::gh_logins()
    }
}

/// Whether a sandbox mounts `/dev/null` over `file`, hiding it from this process.
fn hidden_by_sandbox(file: &Path) -> bool {
    std::fs::metadata(file).is_ok_and(|meta| crate::platform::is_char_device(&meta))
}

/// [`hidden_by_sandbox`], or `file` can't be opened, as under macOS
/// Seatbelt, which denies even its metadata, so `exists()` says false.
pub(crate) fn hidden_or_unopenable(file: &Path) -> bool {
    hidden_by_sandbox(file)
        || std::fs::File::open(file).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
}

/// Whether a sandbox hides Claude's credentials file: as
/// [`hidden_or_unopenable`] or as an empty file.
fn credentials_hidden(paths: &Paths) -> bool {
    let file = paths.claude_dir().join(".credentials.json");
    hidden_or_unopenable(&file)
        || std::fs::metadata(&file).is_ok_and(|meta| meta.is_file() && meta.len() == 0)
}

/// With the credentials hidden, `claude auth status` reports a logout that
/// isn't there, so that case only warns. Without a Claude config Claude isn't
/// asked: `claude auth status` would create one, and doctor writes nothing.
fn claude_login_check(logins: &dyn Logins, paths: Option<&Paths>) -> Check {
    if let Some(paths) = paths
        && paths.claude_json.try_exists().is_ok_and(|exists| !exists)
    {
        return failure(
            "claude login",
            format!(
                "Claude has never run here: {} doesn't exist",
                paths.claude_json.display()
            ),
            "run `claude`, then `/login`".into(),
        );
    }
    let hidden = paths.is_some_and(credentials_hidden);
    match logins.claude_logged_in() {
        Ok(true) => ok("claude login", "logged in".into()),
        Ok(false) if hidden => warning(
            "claude login",
            "Claude's sign-in is hidden from this sandbox, so this check didn't run".into(),
            "run loopherd doctor from your own shell".into(),
        ),
        Ok(false) => failure(
            "claude login",
            "Claude isn't logged in".into(),
            "run `claude`, then `/login`".into(),
        ),
        Err(e) => failure(
            "claude login",
            format!("can't tell whether Claude is logged in: {e:#}"),
            "install Claude Code, then run `claude`, then `/login`".into(),
        ),
    }
}

fn herds_in(paths: &Paths, only: Option<&str>) -> Vec<String> {
    match only {
        Some(herd) => vec![herd.to_string()],
        None => paths.definitions.names().unwrap_or_default(),
    }
}

/// A herd's main checkout (its `repo`) that Claude doesn't trust warns.
fn checkout_trust_checks(paths: &Paths, only: Option<&str>) -> Vec<Check> {
    let trust = crate::trust::Trust::of(paths);
    let hidden = hidden_or_unopenable(&paths.claude_json);
    herds_in(paths, only)
        .into_iter()
        .filter_map(|herd| {
            let repo = crate::herd::checked_repo(paths, &herd).ok()?;
            let name = format!("herd {herd} trust");
            if hidden {
                return Some(hidden_check(&name, &paths.claude_json));
            }
            Some(checkout_trust_check(&trust, &name, &repo))
        })
        .collect()
}

fn checkout_trust_check(trust: &crate::trust::Trust, name: &str, repo: &Path) -> Check {
    let shown = repo.display();
    let accept = format!("run `claude` in {shown} once and accept");
    match trust.trusts(repo) {
        Ok(Trusted::Yes) => ok(name, shown.to_string()),
        Ok(Trusted::No) => warning(name, format!("Claude doesn't trust {shown}"), accept),
        Ok(Trusted::Misspelled(misspelling)) => warning(
            name,
            format!("Claude doesn't trust {shown}: {}", misspelling.detail()),
            misspelling.fix(),
        ),
        Err(e) => warning(
            name,
            format!("can't tell whether Claude trusts {shown}: {e:#}"),
            "fix the file the error names; it must be valid JSON".into(),
        ),
    }
}

/// Each herd with a github.com repo needs gh logged in as its account; a
/// herd whose file names no account needs any login.
fn github_login_checks(paths: &Paths, only: Option<&str>, logins: &dyn Logins) -> Vec<Check> {
    let github: Vec<String> = herds_in(paths, only)
        .into_iter()
        .filter(|herd| {
            crate::herd::checked_repo(paths, herd)
                .is_ok_and(|repo| crate::github::github_com_origin(&repo).is_ok())
        })
        .collect();
    if github.is_empty() {
        return vec![];
    }
    let found = logins.gh_logins();
    github
        .into_iter()
        .map(|herd| {
            let name = format!("herd {herd} gh");
            let account = crate::init::recorded_account(paths, &herd);
            match (&found, account) {
                (Err(e), _) => failure(
                    &name,
                    format!("can't read gh's logins: {e:#}"),
                    "install the GitHub CLI, then run `gh auth login`".into(),
                ),
                (Ok(logins), Some(account)) if logins.contains(&account) => {
                    ok(&name, format!("logged in as {account}"))
                }
                (Ok(_), Some(account)) => failure(
                    &name,
                    format!("gh has no login for {account}"),
                    format!("run `gh auth login` and sign in as {account}"),
                ),
                (Ok(logins), None) if !logins.is_empty() => ok(&name, "logged in".into()),
                (Ok(_), None) => failure(
                    &name,
                    "gh has no GitHub login".into(),
                    "run `gh auth login`".into(),
                ),
            }
        })
        .collect()
}

fn hidden_check(name: &str, file: &Path) -> Check {
    warning(
        name,
        format!(
            "{} is hidden from this sandbox, so this check didn't run",
            file.display()
        ),
        "run loopherd doctor from your own shell".into(),
    )
}

/// One warning per clone loopherd trusted that is gone, or remade since its
/// retire, while Claude's entry for it remains; removes nothing, as the next feed does.
fn trust_checks(paths: &Paths) -> Vec<Check> {
    let trust = crate::trust::Trust::of(paths);
    match trust.left_behind() {
        Ok(left) => left
            .into_iter()
            .map(|grant| {
                let (dir, file) = (grant.dir, grant.config.display());
                let (gone, left) = match Path::new(&dir).exists() {
                    true => ("was retired and something made it again", "entry for"),
                    false => ("is gone", "trust in"),
                };
                warning(
                    "trusted clone",
                    format!("{dir} {gone}, but Claude's {left} it remains in {file}"),
                    format!("the next feed removes it; or remove projects[\"{dir}\"] from {file}"),
                )
            })
            .collect(),
        Err(_) if hidden_or_unopenable(&paths.claude_json) => {
            vec![hidden_check("trusted clones", &paths.claude_json)]
        }
        Err(e) => vec![warning(
            "trusted clones",
            format!("can't tell whether trust in gone clones remains: {e:#}"),
            "fix the file the error names; it must be valid JSON".into(),
        )],
    }
}

/// Only ever warns: loopherd runs without its record; only update needs it.
fn install_record_check(paths: &Paths) -> Check {
    let record = crate::update::record_path(paths.config_dir());
    if !record.exists() {
        let (why, fix) = crate::update::no_record(&record);
        return warning("install record", why, fix);
    }
    match crate::update::read_record(paths.config_dir()) {
        Ok(_) => ok("install record", record.display().to_string()),
        Err(e) => {
            let (_, fix) = crate::update::no_record(&record);
            warning(
                "install record",
                format!(
                    "loopherd update can't read {}: {}",
                    record.display(),
                    e.root_cause().to_string().trim_end()
                ),
                fix,
            )
        }
    }
}

/// On a machine paired by an older loopherd, whose sandboxed members could
/// read its authority token: how to replace it. Not on native Windows, where
/// no member has a sandbox to hide the new one.
fn readable_token_check(paths: &Paths) -> Option<Check> {
    let config = paths.config_dir();
    if paths.native_windows || !crate::config::paired(config) {
        return None;
    }
    let device = crate::serve::token_members_could_read(config)?;
    Some(warning(
        "authority token",
        format!(
            "this machine's authority token is in client.json, from an older loopherd, so its \
             sandboxed members could read it and act as {device}"
        ),
        format!(
            "replace it: quit each sandboxed member's Claude and run loopherd revive --name <name>, \
             so its sandbox hides the new one, then on the authority run loopherd authority devices \
             to see whose {device} is, loopherd authority revoke {device} and loopherd authority pair \
             --person <that person>, here run the join command that prints with \
             --device {device}, and restart loopherd host"
        ),
    ))
}

fn config_checks(paths: &Paths, install: &Install) -> Vec<Check> {
    let config = crate::herd::config_file(paths);
    let by_hand = format!("fix {} by hand", config.display());
    let mut checks = vec![install_record_check(paths)];
    checks.extend(readable_token_check(paths));
    let file = match crate::config::read(&config) {
        Ok(file) => {
            checks.push(ok("config", config.display().to_string()));
            Some(file)
        }
        Err(e) => {
            checks.push(failure("config", message(&e), by_hand.clone()));
            None
        }
    };
    if let Some(file) = &file {
        let set = file.shepherd.as_ref().and_then(|s| s.self_restart);
        checks.extend(self_restart_checks(set, &config, install));
    }
    if crate::herd::parses_as_toml(&config) {
        match crate::notify::load(&config) {
            Err(e) => checks.push(failure("notify", message(&e), by_hand)),
            Ok(Some(notify)) if notify.sends_nothing() => checks.push(Check {
                name: "notify".into(),
                status: Status::Warning,
                detail: crate::herd::sends_nothing_warning(&config),
                fix: Some(format!(
                    "turn on one of them, or [notify] enabled = false, {by_hand}"
                )),
            }),
            Ok(_) => {}
        }
    }
    let Some(file) = file else {
        return checks;
    };
    let unset = |name: &str, is_unset: bool| match is_unset {
        true => Check {
            name: name.into(),
            status: Status::Warning,
            detail: format!("unset in {}", config.display()),
            fix: Some("loopherd setup".into()),
        },
        false => ok(name, format!("set in {}", config.display())),
    };
    let shepherd = file.shepherd.as_ref().and_then(|s| s.context_limit);
    let limits_unset =
        file.context_window.is_none() && file.default_context_limit.is_none() && shepherd.is_none();
    // Lead defaults mean nothing until a herd has a lead, so a fresh install doesn't warn.
    if file.lead_defaults.is_some() || some_herd_has_a_lead(paths) {
        checks.push(unset("lead defaults", file.lead_defaults.is_none()));
    }
    checks.push(unset("context limits", limits_unset));
    checks
}

/// Whether any herd file, valid or not, has a `[lead]` table.
fn some_herd_has_a_lead(paths: &Paths) -> bool {
    paths.definitions.names().is_ok_and(|herds| {
        herds.iter().any(|herd| {
            paths
                .definitions
                .read(herd)
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .is_some_and(|table| table.contains_key("lead"))
        })
    })
}

/// With `[shepherd] self_restart` on, set or by default: a prompt can't cancel
/// a self-restart without the UserPromptSubmit hook. Only an explicit `true`
/// asks for `[notify]`, since a give-up still labels the pane.
fn self_restart_checks(set: Option<bool>, config: &Path, install: &Install) -> Vec<Check> {
    let mut checks = vec![];
    if set == Some(false) {
        return checks;
    }
    if !crate::install_hook::prompt_hook_installed(&install.settings).unwrap_or(false) {
        checks.push(warning(
            "self_restart",
            format!(
                "[shepherd] self_restart is on, but loopherd's UserPromptSubmit hook isn't in {}, \
                 so restart --self refuses",
                install.settings.display()
            ),
            install_hook(install),
        ));
    }
    let sends = crate::notify::load(config)
        .is_ok_and(|n| n.is_some_and(|n| n.sends(crate::notify::Kind::SelfRestart)));
    if set == Some(true) && !sends {
        checks.push(warning(
            "self_restart",
            "[shepherd] self_restart is on, but [notify] doesn't send self_restart, so a give-up \
             shows only on the shepherd's pane"
                .into(),
            format!(
                "set [notify] enabled = true with self_restart in its kinds, in {}",
                config.display()
            ),
        ));
    }
    checks
}

/// Why herd `herd`'s lead, with these switches and mode, can't start on native Windows.
fn windows_lead_checks(herd: &str, lead: Option<(Switches, SandboxMode)>) -> Vec<Check> {
    let Some((switches, mode)) = lead else {
        return vec![];
    };
    let mut checks = vec![];
    if mode == SandboxMode::Require {
        checks.push(failure(
            &format!("herd {herd} sandbox"),
            "require: Claude Code has no sandbox on native Windows, so its lead can't start".into(),
            format!("loopherd herd set {herd} lead.sandbox '\"prefer\"', or run the herd in WSL2"),
        ));
    }
    if switches.install {
        let (why, fix) = crate::sandbox::windows_install_refusal(&format!("lead-{herd}"), herd);
        checks.push(failure(&format!("herd {herd} install"), why, fix));
    }
    checks
}

/// D278 item 5's warning: on an authority several people share, a herd not guarded by
/// credentials has members that push and merge as the host's GitHub account for everyone.
fn shared_host_credentials(paths: &Paths, herd: &str, people: usize) -> Check {
    warning(
        &format!("herd {herd} people"),
        format!(
            "{people} people share this authority, and every member pushes and merges with \
             this host's credentials (D278), whoever asked"
        ),
        match paths.native_windows {
            true => format!(
                "run the herd in WSL2, where {} with merge off leaves no member holding \
                 credentials that merge",
                crate::herd::set_credentials_guard(paths, herd)
            ),
            false => format!(
                "{} with merge off, so no member holds credentials that merge",
                crate::herd::set_credentials_guard(paths, herd)
            ),
        },
    )
}

/// D350's warning: on an authority several people share, a template prompt
/// naming the herd's account pushes as it on every person's host.
fn literal_account(paths: &Paths, herd: &str, people: usize) -> Option<Check> {
    let (account, templates) = crate::herd::gh_account::templates_naming_account(paths, herd)?;
    if templates.is_empty() {
        return None;
    }
    let file = paths.definitions.location(herd).unwrap_or_default();
    Some(warning(
        &format!("herd {herd} prompt names {account}"),
        format!(
            "{people} people share this authority, and template {}'s prompt runs gh as {account} \
             on whichever host runs it",
            templates.join(", ")
        ),
        format!(
            "write {{gh_account}} for {account} in those prompts ({}), or loopherd herd upgrade \
             {herd} for a herd init wrote",
            file.display()
        ),
    ))
}

fn herd_checks(paths: &Paths, only: Option<&str>, runs: &Runs) -> Vec<Check> {
    let herds = match only {
        Some(herd) => vec![herd.to_string()],
        None => match paths.definitions.names() {
            Ok(names) => names,
            Err(e) => {
                let fix = format!("fix {} by hand", paths.definitions.folder().display());
                return vec![failure("herd files", message(&e), fix)];
            }
        },
    };
    let mut checks = vec![];
    // An unreadable config.toml fails in config_checks.
    let local = crate::config::read(&paths.config_dir().join("config.toml")).unwrap_or_default();
    let people = crate::keeper::Roster::read(paths.config_dir()).map(|roster| roster.people());
    if let Err(e) = &people {
        checks.push(warning(
            "people",
            message(e),
            format!(
                "fix {} by hand",
                paths.config_dir().join("authority/devices.json").display()
            ),
        ));
    }
    for herd in herds {
        let file = paths.definitions.location(&herd).unwrap_or_default();
        let name = format!("herd {herd}");
        let repo = match crate::herd::checked_repo(paths, &herd) {
            Ok(repo) => repo,
            Err(invalid) => {
                let fix = format!("fix {} by hand", file.display());
                checks.push(failure(&name, invalid, fix));
                continue;
            }
        };
        checks.push(ok(&name, file.display().to_string()));
        let name = format!("herd {herd} repo");
        let set_repo = format!("loopherd herd set {herd} repo '\"<path>\"'");
        checks.push(match repo.exists() {
            false => failure(&name, format!("{} is missing", repo.display()), set_repo),
            true if !repo.is_dir() => failure(
                &name,
                format!("{} is not a directory", repo.display()),
                set_repo,
            ),
            // A worktree's `.git` is a file.
            true if !repo.join(".git").exists() => failure(
                &name,
                format!("{} is not a git repo", repo.display()),
                set_repo,
            ),
            true => ok(&name, repo.display().to_string()),
        });
        match crate::herd::merge_guard(paths, &herd) {
            // Native Windows refuses credentials, so hook is its only guard.
            Ok(Some(MergeGuard::Hook)) if !paths.native_windows => checks.push(warning(
                &format!("herd {herd} merge_guard"),
                "hook: its lead holds your GitHub credentials, so its merges and force-pushes \
                 are stopped only for an honest lead"
                    .into(),
                format!(
                    "{}, then loopherd merge-guard {herd}",
                    crate::herd::set_credentials_guard(paths, &herd)
                ),
            )),
            Ok(Some(MergeGuard::Credentials)) if paths.native_windows => {
                let (why, fix) =
                    crate::sandbox::windows_credentials_refusal(&format!("lead-{herd}"), &herd);
                checks.push(failure(&format!("herd {herd} merge_guard"), why, fix));
            }
            Ok(Some(MergeGuard::Credentials)) => {
                let missing = crate::credentials::missing(paths, &herd)
                    .or_else(|| crate::credentials::ssh_missing(paths, &herd));
                if let Some(missing) = missing {
                    let fix = missing.fix.strip_prefix("run ").unwrap_or(&missing.fix);
                    checks.push(warning(
                        &format!("herd {herd} credentials"),
                        missing.what,
                        fix.into(),
                    ));
                }
            }
            _ => {}
        }
        // Nobody else on the authority this machine joined sees a herd it doesn't share (D508).
        let private = local.joined() && !local.shared.contains_key(&herd);
        if let Ok(people @ 2..) = people
            && !private
        {
            if !crate::herd::guards_by_credentials(paths, &herd).unwrap_or(false) {
                checks.push(shared_host_credentials(paths, &herd, people));
            }
            checks.extend(literal_account(paths, &herd, people));
        }
        let faults = crate::herd::gh_account::faults(paths, &local, &herd);
        checks.extend(faults.into_iter().map(|fault| {
            warning(
                &format!("herd {herd} {}", fault.check),
                fault.what,
                fault.fix,
            )
        }));
        let lead = crate::herd::lead_sandbox(paths, &herd);
        if paths.native_windows {
            checks.extend(windows_lead_checks(&herd, lead.ok()));
        } else if let Ok((_, SandboxMode::Prefer)) = lead {
            checks.push(warning(
                &format!("herd {herd} sandbox"),
                "prefer: its lead starts without the sandbox, guarded by its tool hook alone, \
                 whenever the sandbox can't start"
                    .into(),
                format!("loopherd herd set {herd} lead.sandbox '\"require\"'"),
            ));
        }
        let credentials = matches!(
            crate::herd::merge_guard(paths, &herd),
            Ok(Some(MergeGuard::Credentials))
        );
        // A credentials herd short of `require` already failed as invalid.
        let prefer = matches!(crate::herd::worker(paths, &herd), Ok(w) if w.sandbox == WorkerSandbox::Prefer);
        if prefer && !credentials {
            checks.push(warning(
                &format!("herd {herd} workers"),
                "sandbox prefer: its workers start unsandboxed whenever their sandbox can't start"
                    .into(),
                format!("loopherd herd set {herd} worker.sandbox '\"require\"'"),
            ));
        }
        // Both judge a sandbox native Windows doesn't have.
        if !paths.native_windows {
            checks.extend(loosened_checks(paths, &herd));
            checks.extend(exposure_checks(paths, &herd, runs));
        }
        checks.extend(lead_arg_checks(paths, &herd));
        if let Ok(wanted) = crate::herd::lead_mcp_servers(paths, &herd) {
            let check = format!("herd {herd} mcp_servers");
            checks.extend(mcp_server_checks(
                paths, &check, &wanted, "[lead]", "its lead",
            ));
        }
        checks.extend(worker_guard_checks(paths, &herd));
    }
    checks
}

/// One info line per herd with upgrades it hasn't declined.
fn upgrade_checks(paths: &Paths, only: Option<&str>) -> Vec<Check> {
    // An unreadable herd already failed in herd_checks.
    let pending = crate::herd::pending(paths, &crate::init::tracker_is_local, &|herd| {
        crate::init::lacks_wayfinding_docs(paths, herd)
    })
    .unwrap_or_default();
    pending
        .into_iter()
        .filter(|(herd, _)| only.is_none_or(|only| only == herd))
        .map(|(herd, ids)| Check {
            name: format!("herd {herd} upgrade"),
            status: Status::Info,
            detail: format!(
                "{}: {}",
                crate::herd::new_features(ids.len()),
                ids.join(", ")
            ),
            fix: Some(format!("loopherd herd upgrade {herd}")),
        })
        .collect()
}

/// What would refuse or warn a sandboxed worker of `herd` before `feed`
/// starts one: its herd file's args, `[worker] mcp_servers`, and where its
/// repo is.
fn worker_guard_checks(paths: &Paths, herd: &str) -> Vec<Check> {
    let Ok(worker) = crate::herd::worker(paths, herd) else {
        return vec![];
    };
    if worker.sandbox == WorkerSandbox::Off {
        return vec![];
    }
    let check = format!("herd {herd} worker mcp_servers");
    let mut checks = mcp_server_checks(
        paths,
        &check,
        &worker.mcp_servers,
        "[worker]",
        "a sandboxed worker",
    );
    let Ok(found) = crate::worker_sandbox::configured_arg_findings(paths, herd) else {
        return checks;
    };
    let name = format!("herd {herd} worker args");
    let flags = found.flags.into_iter();
    checks.extend(flags.map(|(line, fix)| failure(&name, line, fix)));
    let disallowed = found.disallowed;
    let fix = format!(
        "drop it (a sandboxed worker takes only {})",
        crate::sandbox::ALLOWED_ARGS
    );
    // A credentials herd under prefer is invalid, so it needs hook as well, as feed says.
    let hook = match crate::herd::guards_by_credentials(paths, herd).unwrap_or(false) {
        true => format!("loopherd herd set {herd} lead.merge_guard '\"hook\"' and "),
        false => String::new(),
    };
    let by_mode = |name: &str, line: String, fix: &str| match worker.sandbox {
        WorkerSandbox::Require => failure(
            name,
            line,
            format!(
                "{fix}, or {hook}loopherd herd set {herd} worker.sandbox '\"prefer\"' to start \
                 its workers with it as a warning"
            ),
        ),
        _ => warning(name, line, fix.into()),
    };
    checks.extend(
        disallowed
            .into_iter()
            .map(|line| by_mode(&name, line, &fix)),
    );
    if let Ok(Some(line)) = crate::worker_sandbox::configured_exposure(paths, herd) {
        let name = format!("herd {herd} worker sandbox repo");
        checks.push(by_mode(&name, line, "move its repo out of it"));
    }
    checks
}

/// Each herd whose `[lead] unix_sockets` reopens every Unix socket to its lead.
fn unix_socket_checks(install: &Install, paths: &Paths, only: Option<&str>) -> Vec<Check> {
    let herds = match only {
        Some(herd) => vec![herd.to_string()],
        None => paths.definitions.names().unwrap_or_default(),
    };
    let interop = match install.wsl_interop {
        true => {
            "; WSL2's Windows interop is enabled on this machine, so it can run Windows \
                 programs outside its sandbox"
        }
        false => "",
    };
    herds
        .into_iter()
        .filter(|herd| crate::sandbox::sockets_open(paths, herd).unwrap_or(false))
        .filter_map(|herd| {
            let lead = crate::lead::lead_name(&herd).ok()?;
            Some(warning(
                &format!("herd {herd} unix_sockets"),
                crate::sandbox::sockets_open_warning(&lead, &herd) + interop,
                format!("loopherd herd unset {herd} lead.unix_sockets"),
            ))
        })
        .collect()
}

/// Each herd whose `[lead] weaker_network_isolation` opens macOS's certificate
/// service to its lead, and on macOS each whose lead's `gh` fails without it.
fn weaker_network_checks(install: &Install, paths: &Paths, only: Option<&str>) -> Vec<Check> {
    let herds = match only {
        Some(herd) => vec![herd.to_string()],
        None => paths.definitions.names().unwrap_or_default(),
    };
    herds
        .into_iter()
        .filter_map(|herd| {
            // A herd with no lead, or an invalid file, has nothing to open.
            let on = crate::herd::lead_weaker_network_isolation(paths, &herd).ok()?;
            let lead = crate::lead::lead_name(&herd).ok()?;
            match on {
                true => Some(warning(
                    &format!("herd {herd} weaker_network_isolation"),
                    crate::sandbox::weaker_network_warning(&lead, &herd),
                    format!("loopherd herd unset {herd} lead.weaker_network_isolation"),
                )),
                false if install.macos => Some(warning(
                    &format!("herd {herd} gh"),
                    format!(
                        "{lead}'s sandbox blocks macOS's certificate service, so its gh calls \
                         fail with x509: OSStatus -26276 and it can't check, review or merge \
                         PRs; the fix opens that service to it, which could carry data out past \
                         its network checks"
                    ),
                    format!("loopherd herd set {herd} lead.weaker_network_isolation true"),
                )),
                false => None,
            }
        })
        .collect()
}

/// Each name in `table`'s `mcp_servers` the human's user scope doesn't
/// configure, for which `whom` isn't started under either mode.
fn mcp_server_checks(
    paths: &Paths,
    check: &str,
    wanted: &[String],
    table: &str,
    whom: &str,
) -> Vec<Check> {
    if wanted.is_empty() {
        return vec![];
    }
    let file = crate::sandbox::user_mcp_file(paths);
    // A credentials member's sandbox mounts /dev/null over the file, hiding the tokens it holds.
    if hidden_by_sandbox(&file) {
        return vec![hidden_check(check, &file)];
    }
    let configured = match crate::sandbox::user_mcp_servers(paths) {
        Ok(configured) => configured,
        Err(e) => {
            return vec![failure(
                check,
                format!("{e:#}, so {whom} isn't started"),
                format!("fix {}", file.display()),
            )];
        }
    };
    wanted
        .iter()
        .filter(|server| !configured.contains_key(*server))
        .map(|server| {
            failure(
                check,
                format!(
                    "{server:?} isn't in your user scope in {}, so {whom} isn't started",
                    file.display()
                ),
                format!(
                    "claude mcp add --scope user {server} …, or drop it from {table} mcp_servers"
                ),
            )
        })
        .collect()
}

/// What the human's own Claude settings loosen in `herd`'s lead's sandbox,
/// failing where that keeps the lead from starting.
fn loosened_checks(paths: &Paths, herd: &str) -> Vec<Check> {
    let loosened =
        crate::lead::lead_name(herd).and_then(|name| crate::sandbox::loosened(paths, &name, herd));
    // A herd whose lead's settings can't be built has that reported by its own check.
    let Ok(lines) = loosened else {
        return vec![];
    };
    finding_checks(paths, herd, "sandbox settings", lines, "remove it")
}

/// What tells whether a lead's Claude still runs.
struct Runs<'a> {
    /// `None` when it can't be read.
    ledger: Option<&'a BTreeMap<String, AgentRecord>>,
    procs: &'a dyn Procs,
    here: Option<&'a Path>,
    /// `None` when herdr didn't list them.
    agents: Option<&'a [Agent]>,
    herdr: &'a dyn Herdr,
}

/// Whether a lead's Claude runs under the settings its file pins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeadRun {
    Sandboxed,
    Unknown,
    NotSandboxed,
}

impl Runs<'_> {
    fn lead(&self, paths: &Paths, name: &str) -> LeadRun {
        let Some(ledger) = self.ledger else {
            return LeadRun::Unknown;
        };
        let Some(lead) = ledger.get(name).filter(|lead| {
            !lead.retired
                && lead.is_lead()
                && lead.unsandboxed.is_none()
                && crate::sandbox::launched_with_settings(paths, name, &lead.claude_args)
        }) else {
            return LeadRun::NotSandboxed;
        };
        if let Some(process) = crate::process::live(self.procs, lead.process) {
            return if self.may_pass_settings(paths, name, process.pid) {
                LeadRun::Sandboxed
            } else {
                LeadRun::NotSandboxed
            };
        }
        // A sandbox's own pid namespace hides the lead's Claude, but not its herdr agent.
        match self.agents {
            Some(agents) if !elsewhere(self.here, lead) => {
                match crate::matching::live_agent(lead, agents) {
                    Some(agent) if self.may_run_unclaimed(paths, lead, agent) => LeadRun::Sandboxed,
                    _ => LeadRun::NotSandboxed,
                }
            }
            _ => LeadRun::Unknown,
        }
    }

    /// Whether a Claude under `lead`'s settings may run in `agent`'s pane,
    /// though the one `lead` claims, if any, isn't live here.
    fn may_run_unclaimed(&self, paths: &Paths, lead: &AgentRecord, agent: &Agent) -> bool {
        match self.pane(agent) {
            PaneSight::NoRuntime => false,
            PaneSight::Shown(foreground) => {
                let mut claudes = foreground
                    .into_iter()
                    .filter(|&pid| crate::process::runs_claude(self.procs, pid))
                    .peekable();
                if claudes.peek().is_none() {
                    // With no claim to have died, its Claude may still be starting.
                    return lead.process.is_none();
                }
                claudes.any(|pid| self.may_pass_settings(paths, &lead.name, pid))
            }
            PaneSight::Hidden | PaneSight::Unread => true,
        }
    }

    fn pane(&self, agent: &Agent) -> PaneSight {
        PaneSight::of(self.herdr, self.procs, &agent.pane_id, HERDR_TIMEOUT)
    }

    /// Whether `pid`'s command line passes lead `name`'s settings, or can't be
    /// read. herdr resumes a Claude without them.
    fn may_pass_settings(&self, paths: &Paths, name: &str, pid: u32) -> bool {
        self.procs
            .cmdline(pid)
            .is_none_or(|args| crate::sandbox::launched_with_settings(paths, name, &args))
    }
}

/// A lead whose worktree sits where Claude Code's sandbox opens writes, failing
/// where that keeps it from starting.
/// One running sandboxed is judged by the temp dirs its settings pin, and
/// warned where this env would pin others; one that may be, by its pin alone.
fn exposure_checks(paths: &Paths, herd: &str, runs: &Runs) -> Vec<Check> {
    let Ok(name) = crate::lead::lead_name(herd) else {
        return vec![];
    };
    let run = runs.lead(paths, &name);
    if run == LeadRun::Unknown && !crate::sandbox::pins_temp_dir(paths, &name) {
        return vec![Check {
            name: format!("herd {herd} sandbox repo"),
            status: Status::Info,
            detail: format!(
                "not checked: doctor can't tell whether {name} runs, and its settings pin no \
                 temp dir to judge it by"
            ),
            fix: None,
        }];
    }
    let running_sandboxed = run == LeadRun::Sandboxed;
    let mut checks = vec![];
    let by_pin = run != LeadRun::NotSandboxed;
    if let Ok(Some(line)) = crate::sandbox::exposed(paths, &name, herd, by_pin) {
        checks = finding_checks(
            paths,
            herd,
            "sandbox repo",
            vec![line],
            "move its repo out of it",
        );
    }
    if let Some(line) = running_sandboxed
        .then(|| crate::sandbox::pin_mismatch(paths, &name))
        .flatten()
    {
        let (line, fix) = match crate::sandbox::exposed(paths, &name, herd, false) {
            Ok(Some(next)) => (
                format!("{line}, and there {next}"),
                "move its repo out of it, or run loopherd doctor from the shell that starts its \
                 lead"
                    .to_string(),
            ),
            _ => (
                line,
                format!(
                    "run loopherd doctor from the shell that starts its lead, or quit its \
                     Claude and run loopherd revive --name {name} to pin this env's"
                ),
            ),
        };
        checks.push(warning(&format!("herd {herd} sandbox temp dir"), line, fix));
    }
    checks
}

/// Each arg a herd's file passes its lead outside the allowlist, failing where
/// that keeps the lead from starting.
fn lead_arg_checks(paths: &Paths, herd: &str) -> Vec<Check> {
    let name = format!("herd {herd} lead args");
    let (Ok((args, shared)), Ok(lead)) = (
        crate::herd::lead_args(paths, herd),
        crate::lead::lead_name(herd),
    ) else {
        return vec![];
    };
    let fix = match shared {
        true => crate::sandbox::herd_args_fix(herd, "it"),
        false => "drop it".into(),
    };
    let prefix = match shared {
        true => crate::sandbox::Prefix::HerdArgs(herd, &args),
        false => crate::sandbox::Prefix::LeadArgs(&args),
    };
    let mut checks: Vec<Check> = crate::sandbox::launch_flag_refusals(&lead, &args, Some(prefix))
        .into_iter()
        .map(|why| failure(&name, why, fix.clone()))
        .collect();
    let Ok(lines) = crate::sandbox::configured_disallowed_args(paths, herd) else {
        return checks;
    };
    let fix = format!("{fix} (a lead takes only {})", crate::sandbox::ALLOWED_ARGS);
    checks.extend(finding_checks(paths, herd, "lead args", lines, &fix));
    checks
}

fn finding_checks(
    paths: &Paths,
    herd: &str,
    what: &str,
    lines: Vec<String>,
    remove: &str,
) -> Vec<Check> {
    use crate::sandbox::WhenLoosened;
    let Ok(when) = crate::sandbox::when_loosened(paths, herd) else {
        return vec![];
    };
    let name = format!("herd {herd} {what}");
    lines
        .into_iter()
        .map(|line| match when {
            WhenLoosened::Warn => warning(&name, line, remove.into()),
            WhenLoosened::Refuse => failure(
                &name,
                line,
                format!(
                    "{remove}, or loopherd herd set {herd} lead.sandbox '\"prefer\"' to start \
                     its lead with it as a warning"
                ),
            ),
            WhenLoosened::RefuseForCredentials => failure(
                &name,
                line,
                format!(
                    "{remove}; a credentials lead never starts with it, so the other way is \
                     loopherd herd set {herd} lead.merge_guard '\"hook\"'"
                ),
            ),
        })
        .collect()
}

/// The loopherd rulesets on a herd's GitHub repo.
pub trait Rulesets {
    /// Each of [`DEFAULT_BRANCH_RULESET`] and [`FORCE_PUSH_RULESET`] on
    /// `repo`'s GitHub repo, as GitHub returns it.
    fn loopherd_rulesets(&self, repo: &Path) -> Result<Vec<Value>>;
}

struct RepoLead {
    herd: String,
    merge: bool,
    rebase: bool,
    guard: Option<MergeGuard>,
}

/// Each herd whose switches disagree with the loopherd rulesets on its
/// repo, looked up only for repos a credentials lead runs on, since only
/// `loopherd merge-guard` makes them.
pub fn ruleset_checks(paths: &Paths, only: Option<&str>, rules: &dyn Rulesets) -> Vec<Check> {
    let Ok(herds) = paths.definitions.names() else {
        return vec![];
    };
    let mut repos: Vec<(PathBuf, Vec<RepoLead>)> = vec![];
    for herd in herds {
        let (Ok(repo), Ok(Some(switches)), Ok(guard)) = (
            crate::herd::repo(paths, &herd),
            crate::herd::lead_switches(paths, &herd).map(Some),
            crate::herd::merge_guard(paths, &herd),
        ) else {
            continue;
        };
        let lead = RepoLead {
            herd,
            merge: switches.merge,
            rebase: switches.rebase,
            guard,
        };
        match repos
            .iter_mut()
            .find(|(r, _)| crate::worktree::same_dir(r, &repo))
        {
            Some((_, leads)) => leads.push(lead),
            None => repos.push((repo, vec![lead])),
        }
    }
    let mut checks = vec![];
    for (repo, leads) in repos {
        let guarded = leads
            .iter()
            .any(|l| l.guard == Some(MergeGuard::Credentials));
        if !guarded || only.is_some_and(|herd| leads.iter().all(|l| l.herd != herd)) {
            continue;
        }
        let found = match rules.loopherd_rulesets(&repo) {
            Ok(found) => found,
            Err(e) => {
                let names: Vec<&str> = leads.iter().map(|l| l.herd.as_str()).collect();
                let herds = match names.len() {
                    1 => "herd",
                    _ => "herds",
                };
                checks.push(warning(
                    &format!("{herds} {} rulesets", names.join(", ")),
                    format!("can't read the rulesets of {}: {e:#}", repo.display()),
                    "check gh can reach the repo, then loopherd doctor".into(),
                ));
                continue;
            }
        };
        checks.extend(
            disagreements(&repo, &leads, &found, paths.native_windows)
                .into_iter()
                .filter(|(herd, _)| only.is_none_or(|o| o == herd))
                .map(|(_, check)| check),
        );
    }
    checks
}

/// What a credentials lead's token may read on its herd's GitHub repo, and whose it is.
pub trait TokenReads {
    /// The permissions `loopherd land` reads checks through on a private
    /// repo that GitHub refuses the token stored at `token`.
    fn refused(&self, repo: &Path, token: &Path) -> Result<Vec<String>>;
    /// The login of the GitHub user the token stored at `token` acts as.
    fn login(&self, token: &Path) -> Result<String>;
}

/// Whether this machine's gh holds a token that expires for an account.
pub trait ExpiringTokens {
    /// Asks about `account`, or gh's active one, without renewing its token.
    fn expires(&self, account: Option<&str>) -> bool;
    /// The login of gh's active account, on the server it asks by default.
    fn active(&self) -> Option<String>;
}

/// A warning for each gh token of a lead on the herdr at `here` that expires while
/// no broker runs to renew it, as the lead's sandbox stops its own gh doing (D512),
/// and those of [`unled_token_checks`].
fn expiring_token_checks(
    setup: &Setup,
    only: Option<&str>,
    here: Option<&Path>,
    procs: &dyn Procs,
    tokens: &dyn ExpiringTokens,
) -> Vec<Check> {
    let ledger = setup.authority.ledger();
    // An unreadable ledger fails in state_checks.
    let entries = ledger.entries().unwrap_or_default();
    let members: Vec<&AgentRecord> = (entries.values())
        .filter(|r| {
            !r.retired
                && only.is_none_or(|herd| r.herd.as_deref() == Some(herd))
                && r.hosted_elsewhere(ledger.host()).is_none()
        })
        .collect();
    let unserved = members.iter().filter(|r| {
        r.is_lead()
            && here.is_none_or(|here| !elsewhere(Some(here), r))
            && !crate::broker::running(&setup.paths, &r.name)
    });
    let active = std::cell::LazyCell::new(|| tokens.active());
    let mut checks = vec![];
    for lead in unserved {
        let herd = lead.herd.as_deref();
        let Some(named) = herd.and_then(|herd| crate::gh_renewal::account(&setup.paths, herd))
        else {
            continue;
        };
        let name = &lead.name;
        for account in crate::gh_renewal::accounts(named, || (*active).clone()) {
            if !tokens.expires(account.as_deref()) {
                continue;
            }
            let whose = account.unwrap_or("gh's active account".into());
            checks.push(warning(
                &format!("gh token {name}"),
                format!(
                    "the gh token {name} uses, {whose}'s, expires, and no broker is running \
                     to renew it, so its gh and git fetch fail with HTTP 401 once it has"
                ),
                format!(
                    "loopherd revive --name {name}, or gh auth login --no-expiring for a \
                     token that doesn't expire"
                ),
            ));
        }
    }
    let active = || (*active).clone();
    checks.extend(unled_token_checks(
        &setup.paths,
        &members,
        procs,
        tokens,
        &active,
    ));
    checks
}

/// A warning for each herd with a sandboxed worker and no lead among `members`,
/// this machine's unretired ones, whose own gh account's token expires: the
/// worker's sandbox stops its gh renewing it, and no broker does. An open lead's
/// broker does, or its own check says it is down.
fn unled_token_checks(
    paths: &Paths,
    members: &[&AgentRecord],
    procs: &dyn Procs,
    tokens: &dyn ExpiringTokens,
    active: &dyn Fn() -> Option<String>,
) -> Vec<Check> {
    let (leads, workers): (Vec<&AgentRecord>, Vec<&AgentRecord>) =
        members.iter().partition(|r| r.may_be_lead());
    let led: BTreeSet<&str> = leads.iter().filter_map(|r| r.herd.as_deref()).collect();
    let unled: BTreeSet<&str> = (workers.iter())
        .filter(|r| crate::worker_sandbox::runs_sandboxed(paths, procs, r))
        .filter_map(|r| r.herd.as_deref())
        .filter(|herd| !led.contains(herd))
        .collect();
    let check = |herd: &str| {
        let named = crate::gh_renewal::account(paths, herd)?;
        // The herd's own comes first, spelled as gh does; the other isn't looked at (D512).
        let account = crate::gh_renewal::accounts(named, active).swap_remove(0);
        if !tokens.expires(account.as_deref()) {
            return None;
        }
        let whose = account.unwrap_or("gh's active account".into());
        let lead = match crate::herd::lead_sandbox(paths, herd) {
            Ok(_) => format!("loopherd lead {herd}"),
            Err(_) => format!("add a [lead] to its herd file and run loopherd lead {herd}"),
        };
        Some(warning(
            &format!("herd {herd} gh token"),
            format!(
                "the gh token its sandboxed workers use, {whose}'s, expires, and no lead's \
                 broker runs here to renew it, so their gh and git fetch fail with HTTP 401 \
                 once it has"
            ),
            format!(
                "gh auth login --no-expiring for a token that doesn't expire, or {lead}, whose \
                 broker renews it"
            ),
        ))
    };
    unled.into_iter().filter_map(check).collect()
}

/// A warning for each credentials lead whose stored token GitHub refuses
/// the reads `loopherd land` needs, or was made under another GitHub user than
/// the herd's gh account, whose claims alone the claim check counts (D313). A
/// missing token is [`crate::credentials::missing`]'s to report.
pub fn token_checks(paths: &Paths, only: Option<&str>, reads: &dyn TokenReads) -> Vec<Check> {
    // As in ruleset_checks: a credentials herd already fails on native Windows.
    if paths.native_windows {
        return vec![];
    }
    let Ok(herds) = paths.definitions.names() else {
        return vec![];
    };
    // An unreadable config.toml fails in config_checks.
    let local = crate::config::read(&paths.config_dir().join("config.toml")).unwrap_or_default();
    let mut checks = vec![];
    for herd in herds.into_iter().filter(|h| only.is_none_or(|o| o == h)) {
        let token = crate::credentials::files(paths, &herd).token;
        let stored = std::fs::read_to_string(&token).is_ok_and(|t| !t.trim().is_empty());
        let credentials = matches!(
            crate::herd::merge_guard(paths, &herd),
            Ok(Some(MergeGuard::Credentials))
        );
        let Ok(repo) = crate::herd::repo(paths, &herd) else {
            continue;
        };
        if !credentials || !stored {
            continue;
        }
        let name = format!("herd {herd} token");
        let refused = reads.refused(&repo, &token);
        let reads_asked = refused.is_ok();
        match refused {
            Ok(refused) if refused.is_empty() => {}
            Ok(refused) => {
                let granted: Vec<String> =
                    refused.iter().map(|p| format!("{p}: Read-only")).collect();
                checks.push(warning(
                    &name,
                    format!(
                        "GitHub refuses its token {}, so loopherd land can't read a PR's checks",
                        refused.join(" and ")
                    ),
                    format!(
                        "edit the token at https://github.com/settings/personal-access-tokens \
                         to give it {}, as loopherd merge-guard {herd} says",
                        granted.join(" and ")
                    ),
                ));
            }
            Err(e) => checks.push(warning(
                &name,
                format!("can't ask GitHub what its token reads: {e:#}"),
                "check gh can reach the repo, then loopherd doctor".into(),
            )),
        }
        let Some(account) = crate::herd::gh_account::on_this_host(paths, &local, &herd) else {
            continue;
        };
        let name = format!("{name} account");
        match reads.login(&token) {
            Ok(login) if login.eq_ignore_ascii_case(&account) => {}
            Ok(login) => checks.push(warning(
                &name,
                format!(
                    "its token acts as {login} on GitHub, not as the herd's gh account \
                     {account}, so what its members post there is {login}'s, and a claim check \
                     that counts only {account}'s claims ignores theirs"
                ),
                format!(
                    "make the token again, signed in to GitHub as {account}, as loopherd \
                     merge-guard {herd} says"
                ),
            )),
            // The failed reads above already warn that GitHub can't be asked.
            Err(_) if !reads_asked => {}
            Err(e) => checks.push(warning(
                &name,
                format!("can't ask GitHub whose its token is: {e:#}"),
                "check gh can reach GitHub, then loopherd doctor".into(),
            )),
        }
    }
    checks
}

/// For each herd repo whose `.gitattributes` mark files `lockable` (D299):
/// git-lfs is installed and its lock endpoint answers, `lfs.locksverify`
/// isn't off, and every lock the server lists as this git user's has a
/// ledger entry. A repo marking nothing gets no check.
pub fn lfs_lock_checks(
    paths: &Paths,
    only: Option<&str>,
    servers: &dyn crate::lfs_lock::LockServers,
) -> Vec<Check> {
    let Ok(herds) = paths.definitions.names() else {
        return vec![];
    };
    let mut repos: Vec<(PathBuf, Vec<String>)> = vec![];
    for herd in herds.into_iter().filter(|h| only.is_none_or(|o| o == h)) {
        let Ok(repo) = crate::herd::repo(paths, &herd) else {
            continue;
        };
        match repos
            .iter_mut()
            .find(|(r, _)| crate::worktree::same_dir(r, &repo))
        {
            Some((_, herds)) => herds.push(herd),
            None => repos.push((repo, vec![herd])),
        }
    }
    let mut checks = vec![];
    for (repo, herds) in repos {
        // The herd checks already report a repo that isn't a directory.
        if !repo.is_dir() {
            continue;
        }
        let name = match herds.len() {
            1 => format!("herd {} LFS locks", herds[0]),
            _ => format!("herds {} LFS locks", herds.join(", ")),
        };
        checks.extend(lfs_repo_checks(&name, &repo, &paths.state, servers));
    }
    checks
}

fn lfs_repo_checks(
    name: &str,
    repo: &Path,
    state: &Path,
    servers: &dyn crate::lfs_lock::LockServers,
) -> Vec<Check> {
    let shown = repo.display();
    // The herd checks report a repo git can't read.
    if !crate::lfs_lock::marks_lockable(repo).unwrap_or(false) {
        return vec![];
    }
    let server = servers.at(repo);
    if let Err(e) = server.installed() {
        return vec![failure(
            name,
            format!("{shown} marks files lockable, but git-lfs isn't installed: {e:#}"),
            "install git-lfs (https://git-lfs.com), then loopherd doctor".into(),
        )];
    }
    if let Err(e) = server.answers() {
        return vec![failure(
            name,
            format!("git lfs locks --limit 1 doesn't answer in {shown}: {e:#}"),
            "run git lfs locks --limit 1 there and fix its remote or credentials".into(),
        )];
    }
    let mut checks = vec![ok(name, format!("git lfs locks answers in {shown}"))];
    match server.verifies() {
        Ok(keys) => checks.extend(keys.into_iter().filter(|(_, on)| !on).map(|(key, _)| {
            warning(
                name,
                format!(
                    "{key} is false in {shown}, so a push over another user's lock isn't stopped"
                ),
                format!("git -C {shown} config --unset {key}"),
            )
        })),
        Err(e) => checks.push(warning(
            name,
            format!("can't read lfs.locksverify in {shown}: {e:#}"),
            format!("check git config works in {shown}"),
        )),
    }
    match crate::lfs_lock::unrecorded(&*server, state) {
        Ok(locks) => checks.extend(locks.iter().map(|lock| {
            warning(
                name,
                crate::lfs_lock::unrecorded_line(lock),
                format!(
                    "loopherd won't unlock it; if it's no longer wanted, ask whoever took it, \
                     or run git -C {shown} lfs unlock --id {}",
                    lock.id
                ),
            )
        })),
        Err(e) => checks.push(warning(
            name,
            format!("can't list this git user's LFS locks in {shown}: {e:#}"),
            "run git lfs locks --verify there".into(),
        )),
    }
    checks
}

/// The shape of a ruleset loopherd compares, leaving out ids and the like.
fn ruleset_shape(ruleset: &Value) -> (Value, Value, Vec<String>, Vec<String>) {
    let mut rules: Vec<String> = ruleset["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["type"].as_str().map(String::from))
        .collect();
    rules.sort();
    let mut bypass: Vec<String> = ruleset["bypass_actors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| format!("{} {} {}", a["actor_type"], a["actor_id"], a["bypass_mode"]))
        .collect();
    bypass.sort();
    (
        ruleset["enforcement"].clone(),
        ruleset["conditions"]["ref_name"]["include"].clone(),
        rules,
        bypass,
    )
}

fn disagreements(
    repo: &Path,
    leads: &[RepoLead],
    found: &[Value],
    native_windows: bool,
) -> Vec<(String, Check)> {
    let named = |name: &str| found.iter().find(|r| r["name"] == name);
    let shape = |r: &Value| ruleset_shape(r);
    let default_ok = named(DEFAULT_BRANCH_RULESET)
        .is_some_and(|r| shape(r) == shape(&crate::merge_guard::default_branch_ruleset()));
    let default_present = named(DEFAULT_BRANCH_RULESET).is_some();
    // Whether the force-push ruleset lets deploy keys through, when it's loopherd's.
    let force_bypass = named(FORCE_PUSH_RULESET).and_then(|r| {
        [false, true]
            .into_iter()
            .find(|&rebase| shape(r) == shape(&crate::merge_guard::force_push_ruleset(rebase)))
    });
    let force_present = named(FORCE_PUSH_RULESET).is_some();
    let shown = repo.display();
    let mut out = vec![];
    let mut push = |herd: &str, detail: String, fix: String| {
        out.push((
            herd.to_string(),
            warning(&format!("herd {herd} rulesets"), detail, fix),
        ));
    };
    let guarded: Vec<&RepoLead> = leads
        .iter()
        .filter(|l| l.guard == Some(MergeGuard::Credentials))
        .collect();
    for lead in leads {
        let herd = &lead.herd;
        let setup = format!("loopherd merge-guard {herd}");
        // A credentials herd already fails on native Windows, and merge-guard refuses there.
        if lead.guard == Some(MergeGuard::Credentials) && native_windows {
            continue;
        }
        if lead.guard == Some(MergeGuard::Credentials) {
            if !default_ok {
                push(
                    herd,
                    format!(
                        "{shown} has no ruleset {DEFAULT_BRANCH_RULESET} as loopherd merge-guard \
                         makes it, so nothing on GitHub stops a push to the default branch"
                    ),
                    setup.clone(),
                );
            }
            match (force_bypass, lead.rebase) {
                (None, _) => push(
                    herd,
                    format!(
                        "{shown} has no ruleset {FORCE_PUSH_RULESET} as loopherd merge-guard \
                         makes it, so nothing on GitHub stops a force-push"
                    ),
                    setup.clone(),
                ),
                (Some(false), true) => push(
                    herd,
                    format!(
                        "rebase is on, but {FORCE_PUSH_RULESET} stops deploy keys too, so its \
                         lead can't force-push"
                    ),
                    setup.clone(),
                ),
                (Some(true), false) => push(
                    herd,
                    format!("rebase is off, but {FORCE_PUSH_RULESET} lets deploy keys force-push"),
                    setup.clone(),
                ),
                _ => {}
            }
            if let Some(other) = guarded
                .iter()
                .find(|o| o.herd < lead.herd && o.rebase != lead.rebase)
            {
                let on_off = |on: bool| if on { "on" } else { "off" };
                push(
                    herd,
                    format!(
                        "herds {} and {herd} both run on {shown} but need different force-push \
                         bypasses (rebase {} in {}, {} in {herd}), and one ruleset can't \
                         enforce both",
                        other.herd,
                        on_off(other.rebase),
                        other.herd,
                        on_off(lead.rebase)
                    ),
                    "give them the same rebase".into(),
                );
            }
            continue;
        }
        if lead.merge && default_present {
            push(
                herd,
                format!(
                    "its lead has merge on, but {DEFAULT_BRANCH_RULESET} on {shown} stops its \
                     merges"
                ),
                format!(
                    "loopherd herd set {herd} lead.merge false, or run herd {herd} on a repo of its own"
                ),
            );
        }
        if lead.rebase && force_present && !lead.merge {
            push(
                herd,
                format!(
                    "rebase is on, but {FORCE_PUSH_RULESET} on {shown} stops its force-pushes, \
                     made with your credentials"
                ),
                format!(
                    "loopherd herd set {herd} lead.rebase false, or run herd {herd} on a repo of its own"
                ),
            );
        }
    }
    out
}

/// The ledger, pause files and mailboxes, each lead's broker against
/// `binary`, each lead's launch by what `runs` sees of it, and, when herdr was
/// `listed`, each unretired member's pane on this herdr.
/// A fix naming `retire` runs it where `retire_from`'s herdr sees the member.
fn state_checks(
    setup: &Setup,
    only: Option<&str>,
    listed: Option<&Result<Vec<Agent>, Check>>,
    runs: &Runs,
    retire_from: RetireFrom,
    binary: &BrokersOwn,
) -> Vec<Check> {
    let here = runs.here;
    let mut checks = pause_checks(&setup.paths, setup.authority.paused(), only);
    let entries = match setup.authority.ledger().entries() {
        Ok(entries) => entries,
        Err(e) => {
            checks.insert(
                0,
                failure("ledger", message(&e), "fix the ledger by hand".into()),
            );
            return checks;
        }
    };
    checks.insert(0, ok("ledger", format!("{} entries", entries.len())));
    let named_files = lead_named_member_files(&setup.paths, &entries, only, retire_from);
    let members: Vec<_> = entries
        .into_values()
        .filter(|r| only.is_none_or(|herd| r.herd.as_deref() == Some(herd)))
        .collect();
    let mailboxes = setup.authority.mailboxes();
    let local = crate::report::local::dir(setup.authority.local_paths().state);
    for member in &members {
        checks.extend(mailbox_checks(mailboxes, &local, &member.name));
    }
    for member in members.iter().filter(|r| !r.retired) {
        checks.extend(window_check(mailboxes, &member.name));
    }
    let host = setup.authority.ledger().host();
    let members: Vec<_> = members
        .into_iter()
        .filter(|r| r.hosted_elsewhere(host).is_none())
        .collect();
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && r.is_lead())
            .filter_map(|lead| lead_sandbox_check(&setup.paths, lead)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired)
            .filter_map(|member| grown_limit_check(&setup.paths, mailboxes, member)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && r.is_lead())
            .filter_map(|lead| lead_launch_check(&setup.paths, runs, lead)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && !r.may_be_lead())
            .filter_map(|worker| worker_sandbox_check(&setup.paths, runs.procs, worker)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && !r.may_be_lead())
            .filter_map(|worker| worker_reads_token_check(&setup.paths, worker)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && !r.may_be_lead() && r.name.starts_with("lead-"))
            .filter_map(|worker| lead_named_worker_check(&setup.paths, worker, retire_from)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && r.may_be_lead() && !r.is_lead())
            .filter_map(|member| unknown_role_check(&setup.paths, member)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired)
            .filter_map(|member| shepherd_named_member_check(&setup.paths, member, retire_from)),
    );
    checks.extend(named_files);
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && r.is_lead())
            .filter_map(|lead| lead_path_check(&setup.paths, &lead.name)),
    );
    checks.extend(
        members
            .iter()
            .filter(|r| !r.retired && r.is_lead())
            .filter_map(linked_worktree_lead_check),
    );
    let leads: Vec<_> = members
        .iter()
        .filter(|r| !r.retired && r.is_lead())
        .collect();
    // Only leads shown to be on this herdr count; with its socket unknown, a
    // lead recorded on any socket can't be.
    let notified: Vec<&str> = leads
        .iter()
        .filter(|lead| !elsewhere(here, lead))
        .map(|lead| lead.name.as_str())
        .collect();
    checks.extend(lead_notify_check(&setup.paths, &notified));
    // A lead known to be on another herdr has its broker under that herdr's
    // config dir; one whose herdr can't be told apart is checked, as revive starts it.
    checks.extend(
        leads
            .iter()
            .filter(|lead| here.is_none_or(|here| !elsewhere(Some(here), lead)))
            .flat_map(|lead| {
                let broker = broker_check(&setup.paths, &lead.name, binary);
                broker
                    .into_iter()
                    .chain(stuck_check(&setup.paths, &lead.name))
            }),
    );
    if let Some(listed) = listed {
        let unretired: Vec<_> = members.iter().filter(|r| !r.retired).collect();
        checks.extend(pane_checks(listed, here, &unretired));
    }
    checks
}

/// Running `leads` whose questions `[notify]` wouldn't send; a broken table
/// is the notify check's failure.
fn lead_notify_check(paths: &Paths, leads: &[&str]) -> Option<Check> {
    if leads.is_empty() {
        return None;
    }
    let config = crate::herd::config_file(paths);
    let reason = match crate::notify::load(&config) {
        Ok(None) => "[notify] is off",
        Ok(Some(n)) if !n.sends(crate::notify::Kind::Question) => {
            "[notify] kinds leaves out question"
        }
        _ => return None,
    };
    let (who, whose) = match leads {
        [lead] => (format!("lead {lead} is"), "its"),
        _ => (format!("leads {} are", leads.join(", ")), "their"),
    };
    Some(warning(
        "notify",
        format!(
            "{who} running, but {reason}, so {whose} questions reach no one outside the \
             shepherd's pane"
        ),
        format!(
            "set [notify] enabled = true with question in its kinds, in {}",
            config.display()
        ),
    ))
}

/// The loopherd a broker should run: the one on PATH, which `broker-restart`
/// and leads run, else this one.
struct BrokersOwn {
    path: PathBuf,
    on_path: bool,
    in_broker_of: Option<String>,
    move_grace: Duration,
    /// One deadline every broker's move shares, set at the first wait, so doctor waits once.
    moved_by: std::cell::OnceCell<std::time::Instant>,
}

impl BrokersOwn {
    fn of(install: &Install) -> BrokersOwn {
        let (path, on_path) = match install.on_path.as_ref().map(|p| p.canonicalize()) {
            Some(Ok(path)) => (path, true),
            _ => (canonical(&install.running), false),
        };
        BrokersOwn {
            path,
            on_path,
            in_broker_of: install.in_broker_of.clone(),
            move_grace: install.broker_move_grace,
            moved_by: std::cell::OnceCell::new(),
        }
    }

    fn runs(&self, recorded: &crate::broker::Binary) -> bool {
        match FileId::of(&self.path) {
            Some(file) => recorded.file == file,
            None => self.is_at(&recorded.path),
        }
    }

    fn is_at(&self, path: &Path) -> bool {
        canonical(path) == self.path
    }

    /// Whether a broker running `recorded` follows this install: brokers
    /// follow only the loopherd on PATH they were started from, and never on Windows.
    fn followed_by(&self, recorded: &crate::broker::Binary) -> bool {
        let path = recorded.path.to_string_lossy();
        cfg!(unix) && self.on_path && self.is_at(Path::new(path.trim_end_matches(" (deleted)")))
    }
}

/// `path` with links resolved, or as given when it no longer exists.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

impl std::fmt::Display for BrokersOwn {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.on_path {
            true => write!(f, "the loopherd on PATH ({})", self.path.display()),
            false => write!(f, "this one ({})", self.path.display()),
        }
    }
}

/// What a broker records, by `read`, given until `own`'s deadline to move onto
/// `own` when it follows that install, or to write a record it hasn't yet.
fn recorded_after_moving(
    read: crate::broker::ReadRecord,
    own: &BrokersOwn,
) -> crate::broker::Recorded {
    use crate::broker::Recorded;
    let mut pause = Duration::from_millis(1);
    loop {
        let recorded = crate::broker::recorded(read);
        let waits = match &recorded {
            Recorded::Binary(r) => !own.runs(r) && own.followed_by(r),
            Recorded::Unwritten => own.on_path,
            Recorded::Unreadable | Recorded::NoBuild => false,
        };
        let moved_by = own
            .moved_by
            .get_or_init(|| std::time::Instant::now() + own.move_grace);
        if !waits || std::time::Instant::now() >= *moved_by {
            return recorded;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Fails while no broker serves `lead`; warns while one runs another build than `own`.
fn broker_check(paths: &Paths, lead: &str, own: &BrokersOwn) -> Option<Check> {
    broker_check_reading(&crate::broker::record_reader(paths, lead), paths, lead, own)
}

/// As [`broker_check`], taking the broker's lock record from `read`.
fn broker_check_reading(
    read: crate::broker::ReadRecord,
    paths: &Paths,
    lead: &str,
    own: &BrokersOwn,
) -> Option<Check> {
    let name = format!("broker {lead}");
    if !crate::broker::running(paths, lead) {
        return Some(failure(
            &name,
            format!("no broker is running for {lead}, so its loopherd commands fail"),
            format!("loopherd revive --name {lead}"),
        ));
    }
    if crate::broker::restart_owed(paths, lead) {
        let fix = match crate::sandbox::Lead::kept(paths, lead) {
            Ok(Some(_)) => format!("the shepherd runs loopherd broker-restart {lead}"),
            // A broker can't start without its launch record, which only a relaunch rewrites.
            Ok(None) | Err(_) => format!(
                "its launch record is missing or unreadable, so quit its Claude and run \
                 loopherd revive --name {lead}"
            ),
        };
        return Some(warning(
            &name,
            format!(
                "a restart of {lead}'s broker is owed, as one failed or never began, so it may \
                 serve an older PATH or loopherd than its lead's"
            ),
            fix,
        ));
    }
    let failed =
        crate::broker::failed_install(read).is_some_and(|file| FileId::of(&own.path) == Some(file));
    let moving = || {
        !failed
            && matches!(
                crate::broker::recorded(read),
                crate::broker::Recorded::Binary(r) if !own.runs(&r) && own.followed_by(&r)
            )
    };
    if own.in_broker_of.as_deref() == Some(lead) && moving() {
        return Some(ok(
            &name,
            format!("{lead}'s broker runs this check, and moves onto {own} once it is answered"),
        ));
    }
    let recorded = match failed {
        true => crate::broker::recorded(read),
        false => recorded_after_moving(read, own),
    };
    use crate::broker::Recorded;
    let runs = match recorded {
        Recorded::Binary(recorded) if own.runs(&recorded) => return None,
        Recorded::Binary(recorded) if own.is_at(&recorded.path) => format!(
            "an earlier build of {} (loopherd {})",
            own.path.display(),
            recorded.version
        ),
        Recorded::Binary(recorded) => format!(
            "loopherd {} at {}, not {own}",
            recorded.version,
            recorded.path.display()
        ),
        Recorded::NoBuild => {
            format!("a loopherd from before brokers recorded their build, not {own}")
        }
        Recorded::Unwritten => {
            format!("a build its empty lock record doesn't name, maybe not {own}")
        }
        Recorded::Unreadable => {
            format!("a build its unreadable lock record doesn't name, maybe not {own}")
        }
    };
    if failed {
        return Some(warning(
            &name,
            format!(
                "{lead}'s broker couldn't move onto {own}, which failed its startup check \
                 (the lead's mailbox says why), so it serves on {runs}"
            ),
            format!("once the install is fixed, the shepherd runs loopherd broker-restart {lead}"),
        ));
    }
    // A lead's install also runs doctor, and a lead is refused broker-restart.
    Some(warning(
        &name,
        format!("{lead}'s broker runs {runs}, so its lead's commands may fail"),
        format!("the shepherd runs loopherd broker-restart {lead}"),
    ))
}

/// Warns of requests `lead`'s broker took up but keeps failing to remove.
fn stuck_check(paths: &Paths, lead: &str) -> Vec<Check> {
    let stuck = crate::broker::stuck_requests(paths, lead);
    let count = |stuck: &[PathBuf]| match stuck.len() {
        1 => "1 request".to_string(),
        n => format!("{n} requests"),
    };
    let shown = |stuck: &[PathBuf]| {
        let shown: Vec<_> = stuck
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        shown.join(", ")
    };
    let mut checks = vec![];
    if !stuck.answered.is_empty() {
        let (it, its, they) = match stuck.answered.len() {
            1 => ("it", "the reply", "it is"),
            _ => ("them", "their replies", "they are"),
        };
        let kept = humantime::format_duration(crate::broker::REPLY_KEPT);
        checks.push(warning(
            &format!("broker {lead}"),
            format!(
                "{lead}'s broker answered {} over {kept} ago but can't remove {it}, so it keeps \
                 {its} and tries again each round: {}",
                count(&stuck.answered),
                shown(&stuck.answered)
            ),
            format!(
                "close what holds {it} open, such as a virus scanner, or delete {it} by hand, as \
                 {they} answered already"
            ),
        ));
    }
    if !stuck.unanswered.is_empty() {
        let (it, never_run) = match stuck.unanswered.len() {
            1 => ("it", "it never runs"),
            _ => ("them", "they never run"),
        };
        checks.push(warning(
            &format!("broker {lead}"),
            format!(
                "{lead}'s broker started {} longer ago than a lead waits for an answer, and has \
                 neither answered nor removed {it}: {}",
                count(&stuck.unanswered),
                shown(&stuck.unanswered)
            ),
            format!(
                "check that the broker can write {}, and close what holds {it} open, such as a \
                 virus scanner, or delete {it} by hand; {never_run} again, but may have partly run",
                stuck.replies.display()
            ),
        ));
    }
    checks
}

fn pause_checks(paths: &Paths, paused: &dyn Paused, only: Option<&str>) -> Vec<Check> {
    let readings = match only {
        Some(herd) => vec![(herd.to_string(), paused.read(herd))],
        None => match paused.all() {
            Ok(readings) => readings,
            Err(e) => {
                let fix = format!("fix {} by hand", paths.paused.display());
                return vec![failure("pause files", message(&e), fix)];
            }
        },
    };
    readings
        .into_iter()
        .filter_map(|(herd, reading)| match reading {
            Reading::Unreadable(e) => {
                // `pause` needs the herd file; `resume` deletes an orphaned pause too.
                let fix = match crate::herd::require(paths, &herd) {
                    Ok(()) => format!(
                        "loopherd pause {herd} to rewrite it, or loopherd resume {herd} to lift it"
                    ),
                    Err(_) => format!("loopherd resume {herd}"),
                };
                Some(failure(&format!("pause {herd}"), message(&e), fix))
            }
            _ => None,
        })
        .collect()
}

/// A failure each for `name`'s mailbox being unreadable, its flat file
/// being unreadable, and its lines that don't parse. A fix names a file
/// under `local_dir`, the mailboxes' directory on this machine.
fn mailbox_checks(mailboxes: &dyn Mailboxes, local_dir: &Path, name: &str) -> Vec<Check> {
    let check = format!("mailbox {name}");
    let skipped = match mailboxes.history(name) {
        Ok((_, skipped)) => skipped,
        Err(e) => {
            let fix = unreadable_fix(local::shown_mailbox(local_dir, name), &e);
            return vec![failure(&check, message(&e), fix)];
        }
    };
    let mut checks = vec![];
    if let Some(e) = skipped.unreadable_flat_file {
        let flat = local::flat_mailbox(local_dir, name);
        let fix = unreadable_fix(flat.display(), &e);
        checks.push(failure(&check, message(&e), fix));
    }
    let bad_lines = match skipped.bad_lines.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        [first, rest @ ..] => Some(format!("{first} (and {} more bad lines)", rest.len())),
    };
    if let Some(detail) = bad_lines {
        let fix = "fix the mailbox's bad lines by hand".into();
        checks.push(failure(&check, detail, fix));
    }
    checks
}

/// The context window `name`'s last stop was measured against, and its source.
fn window_check(mailboxes: &dyn Mailboxes, name: &str) -> Option<Check> {
    let window = last_window(mailboxes, name)?;
    Some(ok(&format!("context window {name}"), window.to_string()))
}

fn last_window(mailboxes: &dyn Mailboxes, name: &str) -> Option<crate::context::Window> {
    let (entries, _) = mailboxes.history(name).ok()?;
    entries.into_iter().rev().find_map(|e| match e.body {
        crate::report::Body::Stop(stop) => Some(stop.window),
        _ => None,
    })?
}

/// Warns while `member`'s percentage limit is larger than it was before its
/// last stop's model was known, judged by the config as it is now.
fn grown_limit_check(
    paths: &Paths,
    mailboxes: &dyn Mailboxes,
    member: &crate::ledger::AgentRecord,
) -> Option<Check> {
    let window = last_window(mailboxes, &member.name)?;
    let limit = crate::herd::context_limit(paths, member, Some(window.model()?)).ok()?;
    let grown = limit.grown?;
    Some(warning(
        &format!("context limit {}", member.name),
        format!("its {}", grown.detail()),
        grown.fix(),
    ))
}

/// The herdr a fix naming `retire` has it run on: its socket, and what gets it
/// answering when it didn't, since retire closes no tab on a herdr that doesn't.
#[derive(Clone, Copy)]
struct RetireFrom<'a> {
    socket: Option<&'a Path>,
    first: Option<&'static str>,
}

const RESTART_HERDR: &str = "restart herdr's server";

/// Whether `record` is on another herdr than the one at `here`. With herdr's
/// socket unknown, a recorded one can't be shown to be this herdr's.
fn elsewhere(here: Option<&Path>, record: &crate::ledger::AgentRecord) -> bool {
    !record.on_herdr(here)
}

/// herdr's agents, each following the session Claude continued `members`' in,
/// or the failure to list them.
fn listed_agents(herdr: &dyn Herdr, members: &[&AgentRecord]) -> Result<Vec<Agent>, Check> {
    let restart = || RESTART_HERDR.to_string();
    let mut agents = match herdr.agents_within(HERDR_TIMEOUT) {
        Ok(Some(agents)) => agents,
        Ok(None) => {
            let detail = format!(
                "herdr didn't list its agents within {}",
                humantime::format_duration(HERDR_TIMEOUT)
            );
            return Err(failure("members", detail, restart()));
        }
        Err(e) => return Err(failure("members", message(&e), restart())),
    };
    crate::matching::follow_continued(herdr, &mut agents, members.iter().copied());
    Ok(agents)
}

/// Each member on `here`'s herdr whose pane is gone warns; those on another
/// socket are counted, not checked.
fn pane_checks(
    listed: &Result<Vec<Agent>, Check>,
    here: Option<&Path>,
    members: &[&crate::ledger::AgentRecord],
) -> Vec<Check> {
    if members.is_empty() {
        return vec![];
    }
    let agents = match listed {
        Ok(agents) => agents,
        Err(failed) => return vec![failed.clone()],
    };
    let on = here.map_or("herdr's default socket".into(), |s| s.display().to_string());
    let (other, local): (Vec<_>, Vec<_>) =
        members.iter().copied().partition(|r| elsewhere(here, r));
    let mut checks: Vec<Check> = local
        .iter()
        .filter(|r| crate::matching::live_agent(r, agents).is_none())
        .map(|r| {
            let (detail, fix) = match crate::matching::mismatched_session(r, agents) {
                Some(agent) => {
                    let theirs = agent.session_id.as_deref().unwrap_or_default();
                    (
                        format!(
                            "ledger session {} differs from herdr's {theirs} in pane {}",
                            r.session_id.as_deref().unwrap_or_default(),
                            r.pane_id
                        ),
                        format!(
                            "set {}'s session_id to {theirs} in the ledger by hand",
                            r.name
                        ),
                    )
                }
                None => (
                    format!("no live agent matches it (pane {}) on {on}", r.pane_id),
                    format!("loopherd revive --name {0}, or loopherd retire {0}", r.name),
                ),
            };
            Check {
                name: format!("member {}", r.name),
                status: Status::Warning,
                detail,
                fix: Some(fix),
            }
        })
        .collect();
    let live = local.len() - checks.len();
    if live > 0 {
        checks.push(ok("members", format!("{live} live on {on}")));
    }
    if !other.is_empty() {
        checks.push(ok(
            "members elsewhere",
            format!("{} on another herdr socket, not checked", other.len()),
        ));
    }
    checks
}

/// `e` with its causes, as the command that failed would print it.
fn message(e: &anyhow::Error) -> String {
    format!("{e:#}").trim_end().to_string()
}

fn hook_checks(install: &Install) -> Vec<Check> {
    let settings = install.settings.display();
    let stale_on_path = stale_on_path(install);
    let install_hook = install_hook(install);
    let hooks = match crate::install_hook::hooks(&install.settings) {
        Ok(hooks) => hooks,
        Err(e) => {
            return vec![failure(
                "settings",
                format!("{e:#}").trim_end().to_string(),
                format!("fix {settings} by hand, then {install_hook}"),
            )];
        }
    };
    let mut checks: Vec<Check> = hooks
        .iter()
        .map(|hook| {
            let name = format!("{} hook", hook.event);
            match (hook.binaries.is_empty(), hook.event) {
                (false, _) => ok(&name, format!("in {settings}")),
                (true, "UserPromptSubmit") if !install.pane_label => {
                    warning(&name, format!("not in {settings}"), install_hook.clone())
                }
                // Without them view and status list no running subagents, and no
                // block's reason; watch is unaffected.
                (true, "SubagentStart" | "SubagentStop" | "PermissionRequest") => {
                    warning(&name, format!("not in {settings}"), install_hook.clone())
                }
                (true, _) => failure(&name, format!("not in {settings}"), install_hook.clone()),
            }
        })
        .collect();
    let called: Vec<&PathBuf> = hooks.iter().flat_map(|h| &h.binaries).collect();
    checks.push(match &install.on_path {
        None => failure(
            "hook binary",
            "no loopherd on PATH".into(),
            format!("install loopherd on PATH, then {install_hook}"),
        ),
        // A relative path resolves against whatever cwd Claude runs the hook in.
        Some(on_path) => match called
            .iter()
            .find(|b| !b.is_absolute() || !same_file(b, on_path))
        {
            Some(other) => failure(
                "hook binary",
                format!(
                    "hooks call {}, not the loopherd on PATH ({})",
                    other.display(),
                    on_path.display()
                ),
                match stale_on_path {
                    Some(stale) => format!(
                        "put {} before {} on PATH, then {install_hook}",
                        dir_of(&install.running).display(),
                        dir_of(stale).display()
                    ),
                    None => install_hook,
                },
            ),
            None if called.is_empty() => ok("hook binary", "no hooks to check".into()),
            None => ok("hook binary", format!("hooks call {}", on_path.display())),
        },
    });
    checks
}

/// A loopherd first on PATH other than this one; by name it would point
/// the hooks back at itself.
fn stale_on_path(install: &Install) -> Option<&PathBuf> {
    install
        .on_path
        .as_ref()
        .filter(|on_path| !same_file(&install.running, on_path))
}

fn install_hook(install: &Install) -> String {
    let loopherd = match stale_on_path(install) {
        Some(_) => crate::shell::quote(&install.running.to_string_lossy()),
        None => "loopherd".to_string(),
    };
    let mut command = format!("{loopherd} install-hook");
    if install.settings_given {
        let settings = install.settings.to_string_lossy();
        command += &format!(" --settings {}", crate::shell::quote(&settings));
    }
    if let Some(crate::skill::Layout::Direct(dir)) = &install.skill {
        command += &format!(
            " --skills-dir {}",
            crate::shell::quote(&dir.to_string_lossy())
        );
    }
    command
}

/// Whether the skill `install-hook` writes is there with this binary's
/// references and, in the linked layout, Claude's skills dir links to it.
/// Only the linked layout refuses a symlinked skill dir; `--skills-dir` writes through it.
fn skill_check(install: &Install) -> Option<Check> {
    use crate::skill::{Layout, Link};
    let layout = install.skill.as_ref()?;
    let skill = layout.skill();
    let fix = install_hook(install);
    let skill_dir = skill.parent().expect("the skill sits in a directory");
    let stale = crate::skill::stale_references(skill_dir);
    let skill_is_stale =
        || std::fs::read(&skill).is_ok_and(|bytes| bytes != crate::skill::router().as_bytes());
    let installed = |found: String| {
        if skill_is_stale() {
            warning(
                "skill",
                format!(
                    "{} is stale: it doesn't match this binary's router",
                    skill.display()
                ),
                fix.clone(),
            )
        } else if stale.is_empty() {
            ok("skill", found)
        } else {
            warning(
                "skill",
                format!(
                    "{} doesn't match this binary's: {}",
                    skill_dir.join("references").display(),
                    stale.join(", ")
                ),
                fix.clone(),
            )
        }
    };
    let no_skill = || warning("skill", format!("no {}", skill.display()), fix.clone());
    let Layout::Linked { real, link } = layout else {
        return Some(match skill.is_file() {
            true => installed(format!("{} is installed", skill.display())),
            false => no_skill(),
        });
    };
    if std::fs::symlink_metadata(skill_dir).is_ok_and(|m| m.is_symlink()) {
        return Some(warning(
            "skill",
            format!(
                "{} is a symlink, which install-hook won't write through",
                skill_dir.display()
            ),
            format!("move {} aside, then {fix}", skill_dir.display()),
        ));
    }
    let at = link.join("loopherd");
    Some(match crate::skill::link_state(real, link) {
        Link::Ours if at.join("SKILL.md").is_file() => {
            installed(format!("{} links to {}", at.display(), skill.display()))
        }
        Link::Ours => no_skill(),
        Link::Missing => warning("skill", format!("no {}", at.display()), fix),
        Link::OldCopy => warning("skill", format!("{} isn't a symlink", at.display()), fix),
        Link::Foreign(why) => warning(
            "skill",
            format!("{} {why}", at.display()),
            format!("move {} aside, then {fix}", at.display()),
        ),
    })
}

fn dir_of(binary: &Path) -> &Path {
    binary.parent().unwrap_or(binary)
}

fn running_binary(install: &Install) -> Check {
    let running = install.running.display();
    match &install.on_path {
        Some(on_path) if !same_file(&install.running, on_path) => warning(
            "running binary",
            format!(
                "this is {running}, not the loopherd on PATH ({})",
                on_path.display()
            ),
            "run the loopherd on PATH".into(),
        ),
        _ => ok("running binary", running.to_string()),
    }
}

/// How long herdr's status probe may take; a wedged server never answers.
const HERDR_TIMEOUT: Duration = Duration::from_secs(5);

/// The herdr checks, what gets its server answering (`None` when it answered),
/// the socket of a herdr that is running, answering or not, and the socket
/// `retire` here would compare a record's against, running or not.
fn herdr_checks(
    herdr: &dyn Herdr,
    install: &Install,
) -> (
    Vec<Check>,
    Option<&'static str>,
    Option<PathBuf>,
    Option<PathBuf>,
) {
    match herdr.server(HERDR_TIMEOUT) {
        Ok(Server::Running { socket, version }) => {
            let mut checks = running_checks(socket.clone(), version);
            checks.push(plugin_check(herdr));
            (checks, None, socket.clone(), socket)
        }
        Ok(Server::NoAnswer { socket }) => {
            let check = unreached(Ok(Server::NoAnswer {
                socket: socket.clone(),
            }));
            (vec![check], Some(RESTART_HERDR), socket.clone(), socket)
        }
        Ok(Server::NotRunning { socket }) => {
            let check = unreached(Ok(Server::NotRunning {
                socket: socket.clone(),
            }));
            (vec![check], Some("start herdr"), None, socket)
        }
        Ok(Server::Missing) => {
            let (check, first) = missing(install);
            (vec![check], Some(first), None, herdr.socket())
        }
        Err(e) => (
            vec![unreached(Err(e))],
            Some(RESTART_HERDR),
            None,
            // Asking again has no time limit, and this herdr just failed.
            herdr.unasked_socket(),
        ),
    }
}

fn on(socket: Option<PathBuf>) -> String {
    match socket {
        Some(socket) => socket.display().to_string(),
        None => "herdr's default socket".into(),
    }
}

fn unreached(server: Result<Server>) -> Check {
    match server {
        Ok(Server::Running { .. }) => unreachable!("a running server is reached"),
        Ok(Server::Missing) => unreachable!("missing() names a missing herdr"),
        Ok(Server::NotRunning { socket }) => {
            let detail = format!("no herdr server answers on {}", on(socket));
            failure("herdr", detail, "herdr".into())
        }
        Ok(Server::NoAnswer { socket }) => {
            let detail = format!(
                "herdr didn't answer on {} within {}",
                on(socket),
                humantime::format_duration(HERDR_TIMEOUT)
            );
            failure("herdr", detail, RESTART_HERDR.into())
        }
        Err(e) => failure("herdr", message(&e), RESTART_HERDR.into()),
    }
}

/// The check for a missing herdr, and what gets its server answering, which
/// neither the CLI nor a PATH entry does alone.
fn missing(install: &Install) -> (Check, &'static str) {
    if let Some(herdr) = (install.herdr_off_path)() {
        let check = failure(
            "herdr",
            format!(
                "no herdr on PATH, though it's installed at {}",
                herdr.display()
            ),
            format!("add {} to PATH", dir_of(&herdr).display()),
        );
        return (check, "put herdr on PATH and start herdr");
    }
    let lookalikes = (install.herdr_lookalikes)();
    let at = |kind: &str| -> Vec<String> {
        (lookalikes.iter())
            .filter(|path| lookalike_kind(path) == kind)
            .map(|path| path.display().to_string())
            .collect()
    };
    let found: Vec<String> = [DESKTOP_APP, CORE, MAYBE_CORE]
        .into_iter()
        .map(|kind| (kind, at(kind)))
        .filter(|(_, at)| !at.is_empty())
        .map(|(what, at)| format!("{what} at {}", at.join(" and ")))
        .collect();
    let detail = match found.is_empty() {
        true => "no herdr on PATH".into(),
        false => format!(
            "no herdr on PATH; found {}, not the herdr CLI loopherd needs",
            found.join(" and ")
        ),
    };
    let install_cli = match install.native_windows {
        true => {
            r#"powershell -ExecutionPolicy Bypass -c "irm https://herdr.dev/install.ps1 | iex""#
        }
        false => "curl -fsSL https://herdr.dev/install.sh | sh",
    };
    let fix = format!("install the herdr CLI: {install_cli}");
    (
        failure("herdr", detail, fix),
        "install the herdr CLI and start herdr",
    )
}

const DESKTOP_APP: &str = "herdr's desktop app";
const CORE: &str = "herdr-core";
// hc is also other tools' name, Holochain's among them.
const MAYBE_CORE: &str = "an hc that may be herdr-core";

// By text, not file_name, so a Windows path reads the same on any host.
fn lookalike_kind(path: &Path) -> &'static str {
    let text = path.to_string_lossy();
    let name = text.rsplit(['/', '\\']).next().unwrap_or(&text);
    match name.strip_suffix(".exe").unwrap_or(name) {
        // "Herdr" is the program inside macOS's Herdr.app.
        "herdr-app" | "Herdr" => DESKTOP_APP,
        "hc" => MAYBE_CORE,
        _ => CORE,
    }
}

/// The herdr CLI in `home`'s `.local/bin`, when that dir isn't on `path`: its
/// installer puts it there and only warns. `None` on Windows, where the
/// installer adds its own dir to PATH.
pub fn herdr_off_path(
    path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
    windows: bool,
) -> Option<PathBuf> {
    let home = home.filter(|home| home.is_absolute() && !windows)?;
    let bin = home.join(".local").join("bin");
    let herdr = bin.join("herdr");
    let runs = (herdr.metadata()).is_ok_and(|m| m.is_file() && crate::platform::executable(&m));
    let on_path = || {
        path.into_iter()
            .flat_map(std::env::split_paths)
            .any(|dir| same_file(&dir, &bin))
    };
    (runs && !on_path()).then_some(herdr)
}

/// herdr's desktop app and herdr-core on `path` and where their installers
/// put them, which a shell opened before the install has no PATH entry for:
/// `local_app_data`'s `Programs` on Windows, `home`'s `.local/bin` elsewhere.
/// `applications` is macOS's `/Applications`, `None` elsewhere; the `.dmg`'s app
/// goes there, or in `home`'s own `Applications`, with no link in `.local/bin`.
pub fn herdr_lookalikes(
    path: Option<&std::ffi::OsStr>,
    local_app_data: Option<&Path>,
    home: Option<&Path>,
    applications: Option<&Path>,
    windows: bool,
) -> Vec<PathBuf> {
    let suffix = if windows { ".exe" } else { "" };
    let on_path = path.into_iter().flat_map(std::env::split_paths);
    let installed: Vec<PathBuf> = match windows {
        true => (local_app_data.into_iter())
            .flat_map(|local| {
                ["herdr-app", "herdr-core"].map(|app| local.join("Programs").join(app))
            })
            .collect(),
        false => home
            .map(|home| home.join(".local").join("bin"))
            .into_iter()
            .collect(),
    };
    let bundles = applications.into_iter().flat_map(|all_users| {
        let own = home.map(|home| home.join("Applications"));
        [Some(all_users.to_path_buf()), own]
            .into_iter()
            .flatten()
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("Herdr.app/Contents/MacOS/Herdr"))
    });
    let candidates = (on_path.chain(installed))
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            ["herdr-core", "herdr-app", "hc"].map(|name| dir.join(format!("{name}{suffix}")))
        })
        .chain(bundles)
        .filter(|p| p.is_file());
    let mut found: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        match found.iter().position(|seen| same_file(seen, &candidate)) {
            None => found.push(candidate),
            // An hc linked to a herdr-core later on PATH takes the definite name.
            Some(i) if lookalike_kind(&found[i]) == MAYBE_CORE => found[i] = candidate,
            Some(_) => {}
        }
    }
    found
}

fn running_checks(socket: Option<PathBuf>, version: Option<String>) -> Vec<Check> {
    let socket = on(socket);
    let upgrade = format!("upgrade herdr to {MIN_HERDR} or later and restart its server");
    let check = match version {
        None => failure(
            "herdr version",
            "herdr's server didn't report a version".into(),
            upgrade,
        ),
        Some(version) => match numbers(&version) {
            None => failure(
                "herdr version",
                format!("can't read herdr's version {version:?}"),
                upgrade,
            ),
            Some(v) if Some(v) < numbers(MIN_HERDR) => failure(
                "herdr version",
                format!("{version} is older than {MIN_HERDR}"),
                upgrade,
            ),
            Some(_) => ok("herdr version", version),
        },
    };
    vec![ok("herdr", format!("answers on {socket}")), check]
}

/// Windows has a manifest of its own, with no `sh` wrapper.
const PLUGIN_INSTALL: &str = if cfg!(windows) {
    "herdr plugin install junderdo/loopherd/herdr-plugin-windows"
} else {
    "herdr plugin install junderdo/loopherd/herdr-plugin"
};

/// Whether herdr installed `plugin` from loopherd's own repo, not a fork.
fn ours_on_github(plugin: &crate::herdr::Plugin) -> bool {
    (plugin.repo.as_deref()).is_some_and(|repo| repo.eq_ignore_ascii_case("junderdo/loopherd"))
}

/// Only ever warns: loopherd works without its herdr plugin.
fn plugin_check(herdr: &dyn Herdr) -> Check {
    let ours = env!("CARGO_PKG_VERSION");
    let unavailable = "so its actions, popups and event hooks are unavailable";
    let plugin = match herdr.plugin("loopherd", HERDR_TIMEOUT) {
        Ok(Some(plugin)) => plugin,
        Ok(None) => {
            return warning(
                "herdr plugin",
                format!("loopherd's herdr plugin isn't installed, {unavailable}"),
                PLUGIN_INSTALL.into(),
            );
        }
        Err(e) => {
            let detail = format!("can't list herdr's plugins: {}", message(&e));
            let fix = "run `herdr plugin list --plugin loopherd` to see why".into();
            return warning("herdr plugin", detail, fix);
        }
    };
    if !plugin.enabled {
        return warning(
            "herdr plugin",
            format!("loopherd's herdr plugin is disabled, {unavailable}"),
            "herdr plugin enable loopherd".into(),
        );
    }
    if plugin.version != ours {
        let newer = numbers(&plugin.version)
            .zip(numbers(ours))
            .is_some_and(|(plugin, ours)| plugin > ours);
        let fix = match &plugin.linked {
            _ if newer => format!("update loopherd to {}", plugin.version),
            Some(dir) => format!(
                "bring the linked plugin at {} to loopherd {ours}",
                dir.display()
            ),
            // `plugin update` refetches the pinned ref, so only an install over it moves.
            None if plugin.pinned.is_some() && ours_on_github(&plugin) => {
                format!("{PLUGIN_INSTALL} --ref v{ours}")
            }
            None => "herdr plugin update loopherd".into(),
        };
        let detail = format!("plugin {} differs from loopherd {ours}", plugin.version);
        return warning("herdr plugin", detail, fix);
    }
    let detail = match &plugin.linked {
        Some(dir) => format!("{ours}, enabled, linked from {}", dir.display()),
        None => format!("{ours}, enabled"),
    };
    ok("herdr plugin", detail)
}

/// How long each herd's `source` or `backlog` may run under `--trackers`.
pub const TRACKER_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs every herd's `source`, or only `only`'s, and `backlog` when set, from
/// the herd's repo, paused herds included. Reports each exit and task count,
/// never the tasks.
pub fn tracker_checks(
    paths: &crate::herd::Paths,
    only: Option<&str>,
    timeout: Duration,
) -> Vec<Check> {
    let names = match only {
        Some(herd) => Ok(vec![herd.to_string()]),
        None => paths.definitions.names(),
    };
    let names = match names {
        Ok(names) => names,
        Err(e) => {
            let detail = format!("{e:#}").trim_end().to_string();
            return vec![failure("trackers", detail, "loopherd herds".into())];
        }
    };
    let mut checks = Vec::new();
    for herd in names {
        let queue = match crate::herd::lead_checks(paths, &herd) {
            Ok((_, Some(queue))) => queue,
            Ok((_, None)) => continue,
            Err(e) => {
                let detail = format!("{e:#}").trim_end().to_string();
                checks.push(failure(
                    &format!("{herd} trackers"),
                    detail,
                    "loopherd herds".into(),
                ));
                continue;
            }
        };
        // The herd checks already report a repo that isn't a directory.
        if !queue.repo.is_dir() {
            continue;
        }
        let commands = [
            ("source", Some(&queue.source)),
            ("backlog", queue.backlog.as_ref()),
        ];
        for (key, command) in commands {
            if let Some(command) = command {
                checks.push(tracker(&herd, key, command, &queue.repo, timeout));
            }
        }
    }
    checks
}

fn tracker(herd: &str, key: &str, command: &str, repo: &Path, timeout: Duration) -> Check {
    let name = format!("{herd} {key}");
    let shown = match command.trim().split_once('\n') {
        Some((first, _)) => format!("{first} …"),
        None => command.trim().to_string(),
    };
    let fix =
        format!("fix {herd}'s queue.{key}, e.g. loopherd herd set {herd} queue.{key} <command>");
    let ran = crate::shell::snippet(command)
        .and_then(|mut sh| crate::shell::run_tree_within(sh.current_dir(repo), timeout));
    let output = match ran {
        Ok(Some(output)) => output,
        Ok(None) => {
            let after = humantime::format_duration(timeout);
            return failure(&name, format!("{shown:?} timed out after {after}"), fix);
        }
        Err(e) => {
            let detail = format!("{shown:?} didn't run in {}: {e:#}", repo.display());
            return failure(&name, detail, fix);
        }
    };
    let exit = match output.status.code() {
        Some(code) => format!("exit {code}"),
        None => output.status.to_string(),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = match stderr.trim().lines().last() {
            None => format!("{shown:?} failed ({exit})"),
            Some(last) => format!(
                "{shown:?} failed ({exit}): {}",
                crate::watch::printable(last)
            ),
        };
        return failure(&name, detail, fix);
    }
    let tasks = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .count();
    ok(&name, format!("{exit}, {tasks} tasks"))
}

/// `major.minor.patch` as numbers, ignoring any pre-release or build suffix.
pub(crate) fn numbers(version: &str) -> Option<[u64; 3]> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

/// Whether both paths lead to one file, through symlinks or hard links.
fn same_file(a: &Path, b: &Path) -> bool {
    match (FileId::of(a), FileId::of(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

fn ok(name: &str, detail: String) -> Check {
    Check {
        name: name.into(),
        status: Status::Ok,
        detail,
        fix: None,
    }
}

fn warning(name: &str, detail: String, fix: String) -> Check {
    Check {
        status: Status::Warning,
        ..failure(name, detail, fix)
    }
}

fn failure(name: &str, detail: String, fix: String) -> Check {
    Check {
        name: name.into(),
        status: Status::Failure,
        detail,
        fix: Some(fix),
    }
}

fn count(checks: &[Check], status: Status) -> usize {
    checks.iter().filter(|c| c.status == status).count()
}

/// Problems with their fixes, one line each, or every check when `verbose`,
/// then the summary line.
pub fn text(checks: &[Check], verbose: bool) -> String {
    let mut out = String::new();
    for check in checks.iter().filter(|c| verbose || c.status != Status::Ok) {
        let status = match check.status {
            Status::Ok => "ok",
            Status::Info => "info",
            Status::Warning => "warning",
            Status::Failure => "failure",
        };
        // A TOML error's caret diagram spans lines; one check stays one line.
        let detail: Vec<&str> = check
            .detail
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        out += &format!("{status} {}: {}", check.name, detail.join(" "));
        if let Some(fix) = &check.fix {
            out += &format!("; fix: {fix}");
        }
        out.push('\n');
    }
    out + &format!(
        "doctor: {} ok, {} warnings, {} failures\n",
        count(checks, Status::Ok),
        count(checks, Status::Warning),
        count(checks, Status::Failure),
    )
}

pub fn json(checks: &[Check]) -> String {
    serde_json::json!({
        "checks": checks,
        "ok": count(checks, Status::Ok),
        "warnings": count(checks, Status::Warning),
        "failures": count(checks, Status::Failure),
    })
    .to_string()
}

/// On a joined machine: fails while `loopherd host`, per `running`, isn't
/// doing each job it has here: sending the authority the writes of this
/// machine's live members of followed herds, which `ledger` holds, and
/// publishing its `shared` herds. `None` when it has neither.
pub fn joined_host_check(
    ledger: &dyn crate::ledger::Ledger,
    shared: &[String],
    running: Result<Running>,
) -> Option<Check> {
    let fix = || "loopherd host".to_string();
    let entries = match ledger.entries() {
        Ok(entries) => entries,
        Err(e) => return Some(failure("host", format!("ledger: {e:#}"), fix())),
    };
    // Only a record stamped with this machine's label is queued for the authority.
    let here = ledger.host();
    let live = (entries.values())
        .filter(|r| !r.retired && here.is_some() && r.host.as_deref() == here)
        .count();
    if live == 0 && shared.is_empty() {
        return None;
    }
    let shared_herds = shared.join(", ");
    Some(match running {
        Ok(Running::OneJob) if live > 0 && !shared.is_empty() => failure(
            "host",
            format!(
                "the loopherd host that runs here is an older one, which publishes {shared_herds} \
                 but doesn't send the writes of {live} members of followed herds here"
            ),
            "update loopherd, then restart loopherd host".into(),
        ),
        Ok(Running::Yes | Running::OneJob) => {
            let sends = format!("sends the writes of {live} members here");
            let publishes = format!("publishes {shared_herds}");
            let jobs = match (live, shared.is_empty()) {
                (0, _) => publishes,
                (_, true) => sends,
                (_, false) => format!("{sends} and {publishes}"),
            };
            ok("host", format!("loopherd host {jobs}"))
        }
        Ok(Running::No) => {
            let unsent = format!(
                "{live} members run here, but no loopherd host sends their writes, \
                 so the authority doesn't see their reports"
            );
            let unpublished = format!(
                "this machine shares {shared_herds}, but no loopherd host publishes what changes \
                 there or runs requests to it"
            );
            let missing = match (live, shared.is_empty()) {
                (0, _) => unpublished,
                (_, true) => unsent,
                (_, false) => format!("{unsent}; {unpublished}"),
            };
            failure("host", missing, fix())
        }
        Err(e) => failure("host", format!("{e:#}"), fix()),
    })
}

/// On a machine joined to `url`: a herd of its own and one it follows, or
/// would, that share a name, of which commands reach only one (D508 item 7).
pub fn clash_check(url: &str, clash: &crate::joined::Clash) -> Check {
    let (herd, file) = (&clash.herd, clash.file.display());
    let unfollow = format!("leave {herd} out of `follow` in config.toml");
    let (used, fix) = match clash.follows {
        true => (
            "the followed one is used, as this machine had it first, and the file is ignored",
            format!("rename or remove {file}, or {unfollow}"),
        ),
        false => (
            "this machine's own is used, as it had it first, and the authority's isn't followed",
            format!("loopherd herd rename {herd} <name>, or {unfollow}"),
        ),
    };
    failure(
        &format!("herd {herd} clash"),
        format!("{url} has a herd {herd}, and so does this machine, in {file}; {used}"),
        fix,
    )
}

/// `config.toml`'s `[shepherds]` names a shepherd for `herd`, which this
/// machine doesn't follow, so nothing reads the entry (D508).
pub fn unfollowed_shepherd_check(herd: &str) -> Check {
    warning(
        &format!("herd {herd} shepherd"),
        format!(
            "[shepherds] {herd} in config.toml does nothing: it is for a herd this machine \
             follows, and it doesn't follow {herd}"
        ),
        format!(
            "remove it from config.toml; for a herd of this machine's own, run \
             loopherd herd set {herd} shepherd <name>"
        ),
    )
}

/// On a machine whose `config.toml` serves an authority on `listen`: warns
/// while its `serve`, per `running`, is down; `None` when it serves none.
pub fn serve_check(listen: &[std::net::SocketAddr], running: Result<bool>) -> Option<Check> {
    const SERVE: &str = "loopherd authority serve";
    let addresses: Vec<String> = listen.iter().map(ToString::to_string).collect();
    if addresses.is_empty() {
        return None;
    }
    let addresses = addresses.join(", ");
    Some(match running {
        Ok(true) => ok("authority serve", format!("{SERVE} is running")),
        Ok(false) => warning(
            "authority serve",
            format!(
                "[authority] listen is {addresses}, but no {SERVE} runs, so no other machine \
                 reaches this one's herds or feeds from their queues"
            ),
            SERVE.into(),
        ),
        Err(e) => warning("authority serve", format!("{e:#}"), SERVE.into()),
    })
}

/// On a joined machine: a warning for each unretired lead of its own whose
/// herd no shepherd's watch here reads, per `watched`, since only this
/// machine's shepherd acts on that lead's handoffs.
pub fn joined_lead_watch_checks(
    ledger: &dyn crate::ledger::Ledger,
    watched: &dyn Fn(&str) -> Result<bool>,
) -> Vec<Check> {
    let here = ledger.host();
    let leads = (ledger.entries().unwrap_or_default().into_values())
        .filter(|r| !r.retired && r.is_lead() && r.hosted_elsewhere(here).is_none());
    let mut checks = vec![];
    for lead in leads {
        let Some(herd) = lead.herd.as_deref() else {
            continue;
        };
        let name = format!("herd {herd} shepherd");
        let fix = format!("start a shepherd here and run its loopherd watch over {herd}");
        match watched(herd) {
            Ok(true) => {}
            Ok(false) => checks.push(warning(
                &name,
                format!(
                    "{} leads {herd} here, but no shepherd's watch here reads {herd}, so no one \
                     acts on its handoffs or a restart that never came",
                    lead.name
                ),
                fix,
            )),
            Err(e) => checks.push(warning(&name, format!("{e:#}"), fix)),
        }
    }
    checks
}

/// Whether a gh account may push to a GitHub repo.
pub trait PushAccess {
    /// What GitHub says of `token`'s push permission on `slug`, `owner/repo`.
    fn can_push(&self, slug: &str, token: &str) -> Result<bool>;
}

/// On a joined machine, for each herd set up here (an entry in `[repos]` or
/// `[gh_accounts]`, or a live member) whose prompts write `{gh_account}`:
/// whether gh holds that account here, and whether it may push to the repo.
pub fn joined_account_checks(
    paths: &Paths,
    ledger: &dyn crate::ledger::Ledger,
    only: Option<&str>,
    github: &dyn PushAccess,
) -> Vec<Check> {
    // An unreadable config.toml fails in config_checks.
    let local = crate::config::read(&paths.config_dir().join("config.toml")).unwrap_or_default();
    if !local.joined() {
        return vec![];
    }
    let here = ledger.host();
    let live = (ledger.entries().unwrap_or_default().into_values())
        .filter(|r| !r.retired && r.hosted_elsewhere(here).is_none())
        .filter_map(|r| r.herd);
    let set_up: std::collections::BTreeSet<String> = (local.repos.keys().cloned())
        .chain(local.gh_accounts.keys().cloned())
        .chain(live)
        .filter(|herd| only.is_none_or(|o| o == herd))
        .collect();
    let host =
        crate::serve::host_label(Some(paths.config_dir())).unwrap_or_else(|| "this machine".into());
    let mut checks = vec![];
    for herd in set_up {
        if !crate::herd::gh_account::used_by_a_prompt(paths, &herd) {
            continue;
        }
        let Some(account) = crate::herd::gh_account::on_this_host(paths, &local, &herd) else {
            continue;
        };
        let name = format!("herd {herd} gh account");
        let token = match (paths.gh_token)(&account) {
            Ok(Some(token)) => token,
            Ok(None) => {
                let why = crate::herd::gh_account::not_logged_in(&account, &host, &herd);
                checks.push(failure(&name, why, format!("gh auth login, as {account}")));
                continue;
            }
            Err(e) => {
                let why = crate::herd::gh_account::unasked(&account, &host);
                let fix = format!("check gh auth token --user {account} answers on {host}");
                checks.push(failure(&name, format!("{why}: {e:#}"), fix));
                continue;
            }
        };
        let unasked = |about: String, e: anyhow::Error| {
            warning(
                &name,
                format!("couldn't ask GitHub whether {account} can push to {about}: {e:#}"),
                "check gh can reach GitHub, then loopherd doctor".into(),
            )
        };
        let slug = crate::herd::repo(paths, &herd)
            .and_then(|repo| Ok(crate::github::github_com_origin(&repo)?.slug));
        let slug = match slug {
            Ok(slug) => slug,
            Err(e) => {
                checks.push(unasked(format!("{herd}'s repo"), e));
                continue;
            }
        };
        checks.push(match github.can_push(&slug, &token) {
            Ok(true) => ok(&name, format!("{account} can push to {slug}")),
            Ok(false) => warning(
                &name,
                format!(
                    "{account} can't push to {slug}; add them as a collaborator \
                     (forks aren't supported, D350)"
                ),
                format!("ask an admin of {slug} to add {account} with write access"),
            ),
            Err(e) => unasked(slug, e),
        });
    }
    checks
}

/// On a joined machine: a warning for each queued write the authority
/// refused for good, which `loopherd host` dropped (`Outbox::refused`).
pub fn refused_writes_checks(refused: Vec<String>) -> Vec<Check> {
    let fix = "fix what each refusal names, then remove the outbox's .refused files and restart \
               loopherd host, which queues again what the authority still lacks";
    let check = |line| warning("outbox", line, fix.into());
    refused.into_iter().map(check).collect()
}

/// 0 when clean or only warnings, 1 on any failure.
pub fn exit_code(checks: &[Check]) -> i32 {
    match count(checks, Status::Failure) {
        0 => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tracker_tests {
    use super::*;

    #[test]
    fn a_tracker_check_hands_git_an_origin_ref_path_unconverted() {
        let repo = tempfile::tempdir().unwrap();
        crate::worktree::testing::repo_with_origin_main_file(
            repo.path(),
            ".scratch/f/a.md",
            "LH-1\nLH-2\n",
        );

        let check = tracker(
            "core",
            "source",
            "git show origin/main:.scratch/f/a.md",
            repo.path(),
            Duration::from_secs(20),
        );

        assert_eq!(
            (check.status, check.detail.as_str()),
            (Status::Ok, "exit 0, 2 tasks")
        );
    }
}

#[cfg(test)]
mod lookalike_tests {
    use super::*;

    fn touch(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        path.to_path_buf()
    }

    #[test]
    fn herdr_lookalikes_on_windows_are_found_on_path_and_under_local_app_data() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let hc = touch(&bin.join("hc.exe"));
        touch(&bin.join("herdr-core"));
        let local = dir.path().join("local");
        let app = touch(
            &local
                .join("Programs")
                .join("herdr-app")
                .join("herdr-app.exe"),
        );
        let core = touch(
            &local
                .join("Programs")
                .join("herdr-core")
                .join("herdr-core.exe"),
        );
        let home = dir.path().join("home");
        touch(&home.join(".local").join("bin").join("herdr-app.exe"));
        let path = std::env::join_paths([&bin, &dir.path().join("empty")]).unwrap();
        assert_eq!(
            herdr_lookalikes(Some(&path), Some(&local), Some(&home), None, true),
            vec![hc.clone(), app.clone(), core.clone()]
        );
        let app_on_path = std::env::join_paths([&bin, app.parent().unwrap()]).unwrap();
        assert_eq!(
            herdr_lookalikes(Some(&app_on_path), Some(&local), Some(&home), None, true),
            vec![hc, app, core],
            "the app found twice is named once"
        );
    }

    #[test]
    fn herdr_lookalikes_off_windows_are_found_on_path_and_in_local_bin() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let hc = touch(&bin.join("hc"));
        touch(&bin.join("herdr-core.exe"));
        let local = dir.path().join("local");
        touch(
            &local
                .join("Programs")
                .join("herdr-app")
                .join("herdr-app.exe"),
        );
        touch(
            &local
                .join("Programs")
                .join("herdr-core")
                .join("herdr-core.exe"),
        );
        let home = dir.path().join("home");
        let app = touch(&home.join(".local").join("bin").join("herdr-app"));
        let path = std::env::join_paths([&bin]).unwrap();
        assert_eq!(
            herdr_lookalikes(Some(&path), Some(&local), Some(&home), None, false),
            vec![hc, app]
        );
    }

    #[test]
    fn herdr_lookalikes_finds_nothing_without_path_or_programs() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        let none = |windows| {
            herdr_lookalikes(
                Some(&path),
                Some(dir.path()),
                Some(dir.path()),
                Some(dir.path()),
                windows,
            )
        };
        assert!(none(true).is_empty());
        assert!(none(false).is_empty());
        assert!(herdr_lookalikes(None, None, None, None, false).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn herdr_lookalikes_search_a_dir_on_path_twice_once() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let app = touch(&bin.join("herdr-app"));
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&bin, &linked).unwrap();
        let path = std::env::join_paths([&bin, &linked]).unwrap();
        assert_eq!(
            herdr_lookalikes(Some(&path), None, None, None, false),
            vec![app]
        );
    }

    #[cfg(unix)]
    #[test]
    fn herdr_lookalikes_name_herdr_core_over_its_hc_link() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let core = touch(&bin.join("herdr-core"));
        std::os::unix::fs::symlink("herdr-core", bin.join("hc")).unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        assert_eq!(
            herdr_lookalikes(Some(&path), None, None, None, false),
            vec![core]
        );
    }

    #[cfg(unix)]
    #[test]
    fn herdr_lookalikes_name_herdr_core_over_an_hc_link_earlier_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let core = touch(&b.join("herdr-core"));
        std::fs::create_dir_all(&a).unwrap();
        std::os::unix::fs::symlink(&core, a.join("hc")).unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(
            herdr_lookalikes(Some(&path), None, None, None, false),
            vec![core]
        );
    }

    #[test]
    fn herdr_lookalikes_name_herdr_core_over_its_hc_hard_link() {
        for (windows, suffix) in [(true, ".exe"), (false, "")] {
            let dir = tempfile::tempdir().unwrap();
            let core = touch(&dir.path().join(format!("herdr-core{suffix}")));
            std::fs::hard_link(&core, dir.path().join(format!("hc{suffix}"))).unwrap();
            let path = std::env::join_paths([dir.path()]).unwrap();
            assert_eq!(
                herdr_lookalikes(Some(&path), None, None, None, windows),
                vec![core]
            );
        }
    }

    fn bundle(applications: &Path) -> PathBuf {
        let app = applications.join("Herdr.app");
        touch(&app.join("Contents").join("MacOS").join("Herdr"))
    }

    #[test]
    fn herdr_lookalikes_on_macos_are_found_in_both_applications_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let (home, applications) = (dir.path().join("home"), dir.path().join("Applications"));
        let (all, own) = (bundle(&applications), bundle(&home.join("Applications")));
        assert_eq!(
            herdr_lookalikes(None, None, Some(&home), Some(&applications), false),
            vec![all.clone(), own]
        );
        assert_eq!(
            herdr_lookalikes(None, None, None, Some(&applications), false),
            vec![all]
        );
        assert!(
            herdr_lookalikes(None, None, Some(&home), None, false).is_empty(),
            "only macOS has an Applications dir"
        );
    }

    #[cfg(unix)]
    #[test]
    fn herdr_lookalikes_name_an_app_bundle_by_its_link_in_local_bin() {
        let dir = tempfile::tempdir().unwrap();
        let (home, applications) = (dir.path().join("home"), dir.path().join("Applications"));
        let own = bundle(&home.join("Applications"));
        let link = home.join(".local/bin/herdr-app");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&own, &link).unwrap();
        assert_eq!(
            herdr_lookalikes(None, None, Some(&home), Some(&applications), false),
            vec![link]
        );
    }

    /// A home whose `.local/bin` holds a runnable herdr, returned after it.
    #[cfg(unix)]
    fn home_with_herdr() -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let herdr = home.path().join(".local/bin/herdr");
        std::fs::create_dir_all(herdr.parent().unwrap()).unwrap();
        crate::test_fakes::executable(&herdr, "");
        (home, herdr)
    }

    #[cfg(unix)]
    #[test]
    fn herdr_off_path_is_the_one_in_local_bin() {
        let (home, herdr) = home_with_herdr();
        let path = std::env::join_paths(["/nowhere/bin"]).unwrap();
        let found = |path| herdr_off_path(path, Some(home.path()), false);
        assert_eq!(found(Some(path.as_os_str())), Some(herdr.clone()));
        assert_eq!(found(None), Some(herdr));
    }

    #[cfg(unix)]
    #[test]
    fn herdr_in_a_local_bin_already_on_path_is_not_off_path() {
        let (home, herdr) = home_with_herdr();
        let linked = home.path().join("linked");
        std::os::unix::fs::symlink(herdr.parent().unwrap(), &linked).unwrap();
        for dir in [herdr.parent().unwrap(), &linked] {
            let path = std::env::join_paths([dir]).unwrap();
            assert_eq!(herdr_off_path(Some(&path), Some(home.path()), false), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_herdr_in_local_bin_that_cant_run_is_not_off_path() {
        let home = tempfile::tempdir().unwrap();
        touch(&home.path().join(".local/bin/herdr"));
        assert_eq!(herdr_off_path(None, Some(home.path()), false), None);
    }

    #[test]
    fn herdr_off_path_finds_nothing_without_a_home_or_on_windows() {
        let home = tempfile::tempdir().unwrap();
        for name in ["herdr", "herdr.exe"] {
            touch(&home.path().join(".local").join("bin").join(name));
        }
        assert_eq!(herdr_off_path(None, Some(home.path()), true), None);
        assert_eq!(herdr_off_path(None, None, false), None);
        assert_eq!(herdr_off_path(None, Some(Path::new("")), false), None);
    }
}

/// What doctor says when herdr is missing, and when it looks for it elsewhere.
#[cfg(test)]
mod missing_herdr_tests {
    use super::*;
    use crate::herdr::fake::FakeHerdr;

    struct NoLogins;

    impl ExpiringTokens for NoLogins {
        fn expires(&self, _: Option<&str>) -> bool {
            false
        }

        fn active(&self) -> Option<String> {
            None
        }
    }

    impl Logins for NoLogins {
        fn claude_logged_in(&self) -> Result<bool> {
            Ok(true)
        }

        fn gh_logins(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    /// An install with no herdr anywhere, in a dir that doesn't exist.
    fn install(native_windows: bool) -> Install {
        let dir = std::env::temp_dir().join("loopherd-doctor-no-such-dir");
        Install {
            settings: dir.join("settings.json"),
            settings_given: false,
            pane_label: false,
            on_path: None,
            running: dir.join("loopherd"),
            sandboxes: vec![],
            wsl_interop: false,
            native_windows,
            macos: false,
            long_paths: None,
            git_bash: None,
            herdr_lookalikes: Box::new(Vec::new),
            herdr_off_path: Box::new(|| None),
            skill: None,
            in_broker_of: None,
            broker_move_grace: Duration::ZERO,
            latest_release: None,
        }
    }

    fn no_herdr() -> FakeHerdr {
        let mut herdr = FakeHerdr::new(&[]);
        herdr.server = Some(Server::Missing);
        herdr
    }

    fn herdr_lines(install: &Install, herdr: &FakeHerdr) -> Vec<String> {
        let procs = crate::process::FakeProcs::pane();
        let setup = Err(anyhow::anyhow!("no setup"));
        let checks = checks(install, &setup, None, herdr, &procs, &NoLogins, &NoLogins).unwrap();
        (text(&checks, true).lines())
            .filter(|line| line.contains(" herdr: "))
            .map(String::from)
            .collect()
    }

    fn missing_herdr_failure(native_windows: bool, lookalikes: &[&str]) -> String {
        let mut install = install(native_windows);
        let lookalikes: Vec<PathBuf> = lookalikes.iter().map(PathBuf::from).collect();
        install.herdr_lookalikes = Box::new(move || lookalikes.clone());
        herdr_lines(&install, &no_herdr()).join("\n")
    }

    #[test]
    fn herdr_is_not_looked_for_elsewhere_while_it_answers() {
        let mut install = install(false);
        install.herdr_lookalikes = Box::new(|| panic!("probed for lookalikes"));
        install.herdr_off_path = Box::new(|| panic!("probed for herdr off PATH"));
        let lines = herdr_lines(&install, &FakeHerdr::new(&[]));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("ok herdr: "), "{lines:?}");
    }

    #[test]
    fn a_missing_herdr_is_looked_for_elsewhere_once() {
        let mut install = install(false);
        let probes = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let (off_path, lookalikes) = (probes.clone(), probes.clone());
        install.herdr_off_path = Box::new(move || {
            off_path.borrow_mut().push("off PATH");
            None
        });
        install.herdr_lookalikes = Box::new(move || {
            lookalikes.borrow_mut().push("lookalikes");
            vec![PathBuf::from("/opt/bin/herdr-core")]
        });
        herdr_lines(&install, &no_herdr());
        assert_eq!(*probes.borrow(), ["off PATH", "lookalikes"]);
    }

    #[test]
    fn a_herdr_off_path_is_named_with_the_dir_to_add_and_no_lookalikes() {
        let mut install = install(false);
        let bin = Path::new("/home/h/.local/bin");
        install.herdr_off_path = Box::new(move || Some(bin.join("herdr")));
        install.herdr_lookalikes = Box::new(|| panic!("probed for lookalikes"));
        assert_eq!(
            herdr_lines(&install, &no_herdr()),
            [format!(
                "failure herdr: no herdr on PATH, though it's installed at {}; \
                 fix: add {} to PATH",
                bin.join("herdr").display(),
                bin.display()
            )]
        );
        assert_eq!(
            herdr_checks(&no_herdr(), &install).1,
            Some("put herdr on PATH and start herdr"),
            "what other checks' fixes have the human do first"
        );
    }

    const WINDOWS_CLI: &str = r#"install the herdr CLI: powershell -ExecutionPolicy Bypass -c "irm https://herdr.dev/install.ps1 | iex""#;
    const UNIX_CLI: &str = "install the herdr CLI: curl -fsSL https://herdr.dev/install.sh | sh";

    #[test]
    fn a_missing_herdr_with_nothing_herdr_like_found_gives_the_cli_install_command() {
        assert_eq!(
            missing_herdr_failure(true, &[]),
            format!("failure herdr: no herdr on PATH; fix: {WINDOWS_CLI}")
        );
        assert_eq!(
            missing_herdr_failure(false, &[]),
            format!("failure herdr: no herdr on PATH; fix: {UNIX_CLI}")
        );
    }

    #[test]
    fn a_missing_herdr_beside_herdrs_desktop_app_says_the_app_is_not_the_cli() {
        let app = r"C:\Users\h\AppData\Local\Programs\herdr-app\herdr-app.exe";
        assert_eq!(
            missing_herdr_failure(true, &[app]),
            format!(
                "failure herdr: no herdr on PATH; found herdr's desktop app at {app}, \
                 not the herdr CLI loopherd needs; fix: {WINDOWS_CLI}"
            )
        );
        assert_eq!(
            missing_herdr_failure(false, &["/usr/local/bin/herdr-app"]),
            format!(
                "failure herdr: no herdr on PATH; found herdr's desktop app at \
                 /usr/local/bin/herdr-app, not the herdr CLI loopherd needs; fix: {UNIX_CLI}"
            )
        );
    }

    #[test]
    fn a_missing_herdr_beside_herdr_core_says_core_is_not_the_cli() {
        let core = r"C:\Users\h\.local\bin\herdr-core.exe";
        let hc = r"C:\Users\h\.local\bin\hc.exe";
        assert_eq!(
            missing_herdr_failure(true, &[core, hc]),
            format!(
                "failure herdr: no herdr on PATH; found herdr-core at {core} and \
                 an hc that may be herdr-core at {hc}, \
                 not the herdr CLI loopherd needs; fix: {WINDOWS_CLI}"
            )
        );
        assert_eq!(
            missing_herdr_failure(false, &["/opt/bin/hc"]),
            format!(
                "failure herdr: no herdr on PATH; found an hc that may be herdr-core at \
                 /opt/bin/hc, not the herdr CLI loopherd needs; fix: {UNIX_CLI}"
            )
        );
    }

    #[test]
    fn a_missing_herdr_beside_both_names_each() {
        assert_eq!(
            missing_herdr_failure(false, &["/opt/bin/herdr-core", "/opt/bin/herdr-app"]),
            format!(
                "failure herdr: no herdr on PATH; found herdr's desktop app at \
                 /opt/bin/herdr-app and herdr-core at /opt/bin/herdr-core, \
                 not the herdr CLI loopherd needs; fix: {UNIX_CLI}"
            )
        );
    }

    #[test]
    fn a_missing_herdr_beside_a_mac_app_bundle_says_the_app_is_not_the_cli() {
        let app = "/Applications/Herdr.app/Contents/MacOS/Herdr";
        assert_eq!(
            missing_herdr_failure(false, &[app]),
            format!(
                "failure herdr: no herdr on PATH; found herdr's desktop app at {app}, \
                 not the herdr CLI loopherd needs; fix: {UNIX_CLI}"
            )
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::herdr::Plugin;
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::ledger::{AgentRecord, FileLedger, Ledger};
    use crate::report::FileMailboxes;
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;

    const EVENTS: [(&str, &str); 8] = [
        ("Stop", "stop-hook"),
        ("StopFailure", "stop-hook"),
        ("SessionStart", "session-hook"),
        ("PreToolUse", "tool-hook"),
        ("UserPromptSubmit", "prompt-hook"),
        ("SubagentStart", "subagent-hook"),
        ("SubagentStop", "subagent-hook"),
        ("PermissionRequest", "permission-hook"),
    ];

    struct Machine {
        dir: tempfile::TempDir,
        install: Install,
        setup: Result<Setup>,
        procs: crate::process::FakeProcs,
        logins: FakeLogins,
    }

    struct FakeLogins {
        claude: bool,
        gh: std::result::Result<Vec<String>, String>,
    }

    impl Logins for FakeLogins {
        fn claude_logged_in(&self) -> Result<bool> {
            Ok(self.claude)
        }

        fn gh_logins(&self) -> Result<Vec<String>> {
            self.gh.clone().map_err(anyhow::Error::msg)
        }
    }

    impl Machine {
        fn paths(&self) -> &Paths {
            &self.setup.as_ref().unwrap().paths
        }

        fn config(&self) -> PathBuf {
            crate::herd::config_file(self.paths())
        }

        fn herd_file(&self, herd: &str, text: &str) {
            std::fs::create_dir_all(self.paths().herds_dir()).unwrap();
            std::fs::write(self.paths().herds_dir().join(format!("{herd}.toml")), text).unwrap();
        }

        /// A herd file for `herd` whose repo is a fresh git repo.
        fn herd(&self, herd: &str) -> PathBuf {
            let repo = self.dir.path().join(format!("repos/{herd}"));
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            // With every template init offers, so `herd upgrade` has nothing to offer it.
            let templates = "[template.grill]\nparams = []\nattended = true\nprompt = \"grill\"\n\
                             [template.wayfinding]\nparams = []\nprompt = \"answer\"\n\
                             [template.grill-batch]\nparams = []\nprompt = \"batch\"\n\
                             [template.groom]\nparams = []\nslot = false\nprompt = \"groom\"\n";
            self.herd_file(
                herd,
                &format!("repo = {:?}\n{templates}", repo.to_str().unwrap()),
            );
            repo
        }

        fn state(&self) -> PathBuf {
            self.dir.path().join("state")
        }

        fn ledger(&self, records: &[AgentRecord]) {
            let mut ledger = FileLedger::new(self.state().join("ledger.json"));
            for record in records {
                ledger.record(record.clone()).unwrap();
            }
        }

        /// Trusts each herd's repo in `.claude.json` unless the test wrote its own entry for it.
        fn trust_herds(&self) {
            let Ok(setup) = &self.setup else {
                return;
            };
            let paths = &setup.paths;
            let path = &paths.claude_json;
            let Ok(herds) = paths.definitions.names() else {
                return;
            };
            let mut config: Value = match std::fs::read_to_string(path) {
                Ok(text) => match serde_json::from_str(&text) {
                    Ok(config) => config,
                    Err(_) => return,
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
                Err(_) => return,
            };
            let Some(projects) = config
                .as_object_mut()
                .map(|o| o.entry("projects").or_insert_with(|| json!({})))
                .and_then(Value::as_object_mut)
            else {
                return;
            };
            for herd in herds {
                let Ok(repo) = crate::herd::checked_repo(paths, &herd) else {
                    continue;
                };
                let Ok(key) = std::fs::canonicalize(&repo) else {
                    continue;
                };
                let key = key.display().to_string();
                projects
                    .entry(key)
                    .or_insert_with(|| json!({"hasTrustDialogAccepted": true}));
            }
            std::fs::write(path, config.to_string()).unwrap();
        }

        fn checks(&self, herd: Option<&str>, herdr: &FakeHerdr) -> Result<Vec<Check>> {
            self.trust_herds();
            checks(
                &self.install,
                &self.setup,
                herd,
                herdr,
                &self.procs,
                &self.logins,
                &Expiring(&[], None),
            )
        }
    }

    const CONFIG: &str = "context_window = 200000\n[lead_defaults]\nmerge = false\n";

    /// A settings file whose hooks for `events` call `exe`, with `exe` both
    /// on PATH and running.
    fn machine(events: &[&str]) -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("bin/loopherd");
        let settings = dir.path().join("settings.json");
        write_hooks(&settings, &exe, events);
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/config.toml"), CONFIG).unwrap();
        std::fs::write(
            dir.path().join("config/install.toml"),
            "kind = \"release\"\ntag = \"v0.2.0\"\n",
        )
        .unwrap();
        let skill = crate::skill::Layout::Linked {
            real: dir.path().join(".agents/skills"),
            link: dir.path().join("skills"),
        };
        crate::skill::install(&skill).unwrap();
        std::fs::write(dir.path().join(".claude.json"), "{}").unwrap();
        let setup = Setup {
            paths: Paths {
                home: dir.path().to_path_buf(),
                claude_json: dir.path().join(".claude.json"),
                ..Paths::configured(&dir.path().join("config"), &dir.path().join("state"))
            },
            authority: EmbeddedAuthority::new(
                &dir.path().join("state"),
                Some(&dir.path().join("config")),
            ),
        };
        Machine {
            install: Install {
                settings,
                settings_given: false,
                pane_label: false,
                on_path: Some(exe.clone()),
                running: exe,
                sandboxes: everywhere(Ok(Sockets::Blocked)),
                wsl_interop: false,
                native_windows: false,
                macos: false,
                long_paths: None,
                git_bash: None,
                herdr_lookalikes: Box::new(Vec::new),
                herdr_off_path: Box::new(|| None),
                skill: Some(skill.clone()),
                in_broker_of: None,
                broker_move_grace: Duration::ZERO,
                latest_release: None,
            },
            setup: Ok(setup),
            procs: crate::process::FakeProcs::pane(),
            logins: FakeLogins {
                claude: true,
                gh: Ok(vec![]),
            },
            dir,
        }
    }

    fn write_hooks(settings: &Path, exe: &Path, events: &[&str]) {
        let mut hooks = serde_json::Map::new();
        for (event, subcommand) in EVENTS.iter().filter(|(e, _)| events.contains(e)) {
            let command = crate::install_hook::hook_command(exe, subcommand).unwrap();
            hooks.insert(event.to_string(), group(event, &command));
        }
        let root = json!({ "hooks": hooks });
        std::fs::write(settings, serde_json::to_vec(&root).unwrap()).unwrap();
    }

    /// A settings group holding one hook running `command`, under Bash for PreToolUse.
    fn group(event: &str, command: &str) -> Value {
        let hooks = json!([{"type": "command", "command": command}]);
        match event {
            "PreToolUse" => json!([{"matcher": "Bash", "hooks": hooks}]),
            _ => json!([{ "hooks": hooks }]),
        }
    }

    const ALL: [&str; 8] = [
        "Stop",
        "StopFailure",
        "SessionStart",
        "PreToolUse",
        "UserPromptSubmit",
        "SubagentStart",
        "SubagentStop",
        "PermissionRequest",
    ];

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[])
    }

    fn run(m: &Machine, herdr: &FakeHerdr) -> (String, i32) {
        run_on(m, None, herdr)
    }

    fn run_on(m: &Machine, herd: Option<&str>, herdr: &FakeHerdr) -> (String, i32) {
        let checks = m.checks(herd, herdr).unwrap();
        (text(&checks, false), exit_code(&checks))
    }

    #[test]
    fn a_sound_install_prints_only_the_summary_and_exits_0() {
        let m = machine(&ALL);
        assert_eq!(
            run(&m, &herdr()),
            ("doctor: 21 ok, 0 warnings, 0 failures\n".into(), 0)
        );
    }

    #[test]
    fn trust_a_late_save_left_for_a_remade_clone_warns_that_it_was_made_again() {
        let m = machine(&ALL);
        let clone = m.dir.path().canonicalize().unwrap().join("remade");
        std::fs::create_dir(&clone).unwrap();
        let trust = crate::trust::Trust::of(m.paths());
        trust.grant(&clone).unwrap();
        std::fs::remove_dir(&clone).unwrap();
        trust.revoke(&clone).unwrap();
        std::fs::create_dir(&clone).unwrap();
        let entry = json!({
            "hasTrustDialogAccepted": false,
            "lastStartTime": 1000,
            "lastGracefulShutdown": true,
        });
        let saved = json!({"projects": { clone.to_str().unwrap(): entry }});
        std::fs::write(&m.paths().claude_json, saved.to_string()).unwrap();

        let checks = trust_checks(m.paths());

        let [check] = &checks[..] else {
            panic!("{} checks", checks.len());
        };
        assert!(
            check
                .detail
                .contains("was retired and something made it again"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn trust_left_for_a_gone_clone_warns_naming_it_and_removes_nothing() {
        let m = machine(&ALL);
        let (gone, kept) = (m.dir.path().join("gone"), m.dir.path().join("kept"));
        std::fs::create_dir_all(&kept).unwrap();
        let (gone, kept) = (gone.to_str().unwrap(), kept.to_str().unwrap());
        std::fs::create_dir_all(m.state()).unwrap();
        let recorded = json!([gone, kept, "/nowhere/dropped"]).to_string();
        std::fs::write(m.state().join("trusted.json"), &recorded).unwrap();
        let config = json!({"projects": {
            gone: {"hasTrustDialogAccepted": true},
            kept: {"hasTrustDialogAccepted": true},
        }})
        .to_string();
        std::fs::write(&m.paths().claude_json, &config).unwrap();

        let checks = m.checks(None, &herdr()).unwrap();

        let left: Vec<&Check> = checks
            .iter()
            .filter(|c| c.name == "trusted clone")
            .collect();
        assert_eq!(left.len(), 1, "{left:#?}");
        assert_eq!(left[0].status, Status::Warning);
        assert!(left[0].detail.contains(gone), "{:?}", left[0].detail);
        let file = std::fs::read_to_string(&m.paths().claude_json).unwrap();
        assert_eq!(file, config);
        let record = std::fs::read_to_string(m.state().join("trusted.json")).unwrap();
        assert_eq!(record, recorded);
    }

    #[test]
    fn trust_that_cant_be_read_warns() {
        let m = machine(&ALL);
        std::fs::create_dir_all(m.state()).unwrap();
        std::fs::write(m.state().join("trusted.json"), r#"["/nowhere/gone"]"#).unwrap();
        std::fs::write(&m.paths().claude_json, "not json").unwrap();

        let checks = m.checks(None, &herdr()).unwrap();

        let check = checks.iter().find(|c| c.name == "trusted clones").unwrap();
        assert_eq!(check.status, Status::Warning, "{check:?}");
    }

    fn skill_link(m: &Machine) -> PathBuf {
        m.dir.path().join("skills/loopherd")
    }

    fn skill_warning(m: &Machine) -> String {
        let (out, code) = run(m, &herdr());
        assert_eq!(code, 0, "{out}");
        out.lines()
            .skip_while(|l| !l.contains("skill"))
            .take(2)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_missing_skill_link_warns_naming_install_hook() {
        let m = machine(&ALL);
        std::fs::remove_file(skill_link(&m)).unwrap();
        let warning = skill_warning(&m);
        assert!(
            warning.contains(&format!("no {}", skill_link(&m).display())),
            "{warning}"
        );
        assert!(warning.contains("loopherd install-hook"), "{warning}");
    }

    #[test]
    fn a_skill_dir_that_isnt_a_symlink_warns_naming_install_hook() {
        let m = machine(&ALL);
        std::fs::remove_file(skill_link(&m)).unwrap();
        std::fs::create_dir(skill_link(&m)).unwrap();
        std::fs::write(skill_link(&m).join("SKILL.md"), crate::skill::router()).unwrap();
        let warning = skill_warning(&m);
        assert!(warning.contains("isn't a symlink"), "{warning}");
        assert!(warning.contains("loopherd install-hook"), "{warning}");
    }

    #[test]
    fn references_that_dont_match_this_binarys_warn_naming_install_hook() {
        let m = machine(&ALL);
        let references = m.dir.path().join(".agents/skills/loopherd/references");
        std::fs::write(references.join("tour.md"), "an older tour").unwrap();
        std::fs::remove_file(references.join("glossary.md")).unwrap();

        let warning = skill_warning(&m);

        assert!(
            warning.contains(&format!(
                "{} doesn't match this binary's: tour.md, glossary.md",
                references.display()
            )),
            "{warning}"
        );
        assert!(warning.contains("loopherd install-hook"), "{warning}");
    }

    #[test]
    fn a_skill_that_differs_from_this_binarys_router_warns_stale_naming_install_hook() {
        let m = machine(&ALL);
        let skill = m.dir.path().join(".agents/skills/loopherd/SKILL.md");
        std::fs::write(&skill, crate::skill::SKILL).unwrap();

        let warning = skill_warning(&m);

        assert!(
            warning.contains(&format!(
                "{} is stale: it doesn't match this binary's router",
                skill.display()
            )),
            "{warning}"
        );
        assert!(warning.contains("loopherd install-hook"), "{warning}");
    }

    #[test]
    fn a_skills_dir_install_with_a_stale_skill_warns_naming_its_skills_dir() {
        let mut m = machine(&ALL);
        let skills = direct(&mut m);
        let skill = skills.join("loopherd/SKILL.md");
        std::fs::write(&skill, "an older skill").unwrap();

        let warning = skill_warning(&m);

        assert!(
            warning.contains(&format!("{} is stale", skill.display())),
            "{warning}"
        );
        assert!(
            warning.contains(&format!(
                "loopherd install-hook --skills-dir {}",
                crate::shell::quote(&skills.to_string_lossy())
            )),
            "{warning}"
        );
    }

    fn direct(m: &mut Machine) -> PathBuf {
        let skills = m.dir.path().join("my-skills");
        let layout = crate::skill::Layout::Direct(skills.clone());
        crate::skill::install(&layout).unwrap();
        m.install.skill = Some(layout);
        skills
    }

    #[test]
    fn a_skills_dir_install_is_ok_when_its_skill_and_references_match() {
        let mut m = machine(&ALL);
        direct(&mut m);

        let (out, code) = run(&m, &herdr());

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("skill"), "{out}");
    }

    #[test]
    fn a_skills_dir_install_through_a_symlinked_skill_dir_is_ok() {
        let mut m = machine(&ALL);
        let skills = direct(&mut m);
        let real = m.dir.path().join("dotfiles-loopherd");
        std::fs::rename(skills.join("loopherd"), &real).unwrap();
        std::os::unix::fs::symlink(&real, skills.join("loopherd")).unwrap();

        let (out, code) = run(&m, &herdr());

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("skill"), "{out}");
    }

    #[test]
    fn a_skills_dir_install_with_stale_references_warns_naming_its_skills_dir() {
        let mut m = machine(&ALL);
        let skills = direct(&mut m);
        let references = skills.join("loopherd/references");
        std::fs::write(references.join("tour.md"), "an older tour").unwrap();

        let warning = skill_warning(&m);

        assert!(
            warning.contains(&format!(
                "{} doesn't match this binary's: tour.md",
                references.display()
            )),
            "{warning}"
        );
        assert!(
            warning.contains(&format!(
                "loopherd install-hook --skills-dir {}",
                crate::shell::quote(&skills.to_string_lossy())
            )),
            "{warning}"
        );
    }

    #[test]
    fn a_skills_dir_without_the_skill_warns_naming_its_skills_dir() {
        let mut m = machine(&ALL);
        let skills = direct(&mut m);
        std::fs::remove_file(skills.join("loopherd/SKILL.md")).unwrap();

        let warning = skill_warning(&m);

        assert!(
            warning.contains(&format!(
                "no {}",
                skills.join("loopherd/SKILL.md").display()
            )),
            "{warning}"
        );
        assert!(
            warning.contains(&format!(
                "loopherd install-hook --skills-dir {}",
                crate::shell::quote(&skills.to_string_lossy())
            )),
            "{warning}"
        );
    }

    #[test]
    fn the_humans_own_files_beside_the_references_dont_warn() {
        let m = machine(&ALL);
        let references = m.dir.path().join(".agents/skills/loopherd/references");
        std::fs::write(references.join("my-notes.md"), "mine").unwrap();

        let (out, code) = run(&m, &herdr());

        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("references"), "{out}");
    }

    #[test]
    fn a_dangling_skill_link_warns_even_when_its_target_reads_right() {
        let m = machine(&ALL);
        let real = m.dir.path().join("dotfiles");
        std::fs::create_dir_all(real.join("skills")).unwrap();
        std::fs::remove_file(skill_link(&m)).unwrap();
        std::fs::remove_dir(m.dir.path().join("skills")).unwrap();
        std::os::unix::fs::symlink(real.join("skills"), m.dir.path().join("skills")).unwrap();
        std::os::unix::fs::symlink("../.agents/skills/loopherd", skill_link(&m)).unwrap();
        assert!(!skill_link(&m).join("SKILL.md").exists());

        let warning = skill_warning(&m);

        assert!(warning.starts_with("warning skill:"), "{warning}");
        assert!(warning.contains("loopherd install-hook"), "{warning}");
    }

    #[test]
    fn a_symlinked_skill_dir_warns_to_move_it_aside() {
        let m = machine(&ALL);
        let real = m.dir.path().join(".agents/skills/loopherd");
        let mine = m.dir.path().join("dotfiles/loopherd");
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::fs::rename(&real, &mine).unwrap();
        std::os::unix::fs::symlink(&mine, &real).unwrap();

        let warning = skill_warning(&m);

        assert!(warning.contains("is a symlink"), "{warning}");
        assert!(
            warning.contains(&format!(
                "move {} aside, then loopherd install-hook",
                real.display()
            )),
            "{warning}"
        );
    }

    #[test]
    fn a_skill_link_pointing_elsewhere_warns_to_move_it_aside() {
        let m = machine(&ALL);
        std::fs::remove_file(skill_link(&m)).unwrap();
        std::os::unix::fs::symlink("/elsewhere/loopherd", skill_link(&m)).unwrap();
        let warning = skill_warning(&m);
        assert!(
            warning.contains("points to /elsewhere/loopherd"),
            "{warning}"
        );
        assert!(
            warning.contains(&format!(
                "move {} aside, then loopherd install-hook",
                skill_link(&m).display()
            )),
            "{warning}"
        );
    }

    #[test]
    fn a_missing_watched_or_tool_hook_fails_naming_install_hook() {
        for missing in ["Stop", "StopFailure", "SessionStart", "PreToolUse"] {
            let events: Vec<&str> = ALL.into_iter().filter(|e| *e != missing).collect();
            let m = machine(&events);
            let (out, code) = run(&m, &herdr());
            assert_eq!(
                out,
                format!(
                    "failure {missing} hook: not in {}; fix: loopherd install-hook\n\
                     doctor: 20 ok, 0 warnings, 1 failures\n",
                    m.install.settings.display()
                ),
            );
            assert_eq!(code, 1);
        }
    }

    fn without(missing: &str) -> Vec<&'static str> {
        ALL.into_iter().filter(|e| *e != missing).collect()
    }

    #[test]
    fn a_missing_subagent_hook_warns_naming_install_hook() {
        for missing in ["SubagentStart", "SubagentStop", "PermissionRequest"] {
            let m = machine(&without(missing));
            let (out, code) = run(&m, &herdr());
            assert_eq!(
                out,
                format!(
                    "warning {missing} hook: not in {}; fix: loopherd install-hook\n\
                     doctor: 20 ok, 1 warnings, 0 failures\n",
                    m.install.settings.display()
                ),
            );
            assert_eq!(code, 0);
        }
    }

    #[test]
    fn a_missing_prompt_hook_warns_unless_pane_label_is_on() {
        let mut m = machine(&without("UserPromptSubmit"));
        let settings = m.install.settings.display().to_string();
        let line =
            format!("UserPromptSubmit hook: not in {settings}; fix: loopherd install-hook\n");
        let self_restart = format!(
            "warning self_restart: [shepherd] self_restart is on, but loopherd's UserPromptSubmit \
             hook isn't in {settings}, so restart --self refuses; fix: loopherd install-hook\n"
        );
        assert_eq!(
            run(&m, &herdr()),
            (
                format!("warning {line}{self_restart}doctor: 20 ok, 2 warnings, 0 failures\n"),
                0
            )
        );
        m.install.pane_label = true;
        assert_eq!(
            run(&m, &herdr()),
            (
                format!("failure {line}{self_restart}doctor: 20 ok, 1 warnings, 1 failures\n"),
                1
            )
        );
    }

    #[test]
    fn a_settings_flag_is_repeated_in_the_fix() {
        let mut m = machine(&ALL[..3]);
        m.install.settings_given = true;
        let (out, _) = run(&m, &herdr());
        assert!(
            out.contains(&format!(
                "fix: loopherd install-hook --settings '{}'\n",
                m.install.settings.display()
            )),
            "{out}"
        );
    }

    #[test]
    fn a_missing_settings_file_fails_every_hook() {
        let mut m = machine(&ALL);
        m.install.settings = m.dir.path().join("absent.json");
        let (out, code) = run(&m, &herdr());
        assert!(
            out.ends_with("doctor: 13 ok, 5 warnings, 4 failures\n"),
            "{out}"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn unparseable_settings_fail_once_naming_the_file() {
        let m = machine(&ALL);
        std::fs::write(&m.install.settings, "{ not json").unwrap();
        let (out, code) = run(&m, &herdr());
        let first = out.lines().next().unwrap();
        assert!(
            first.starts_with(&format!(
                "failure settings: parse {}",
                m.install.settings.display()
            )),
            "{out}"
        );
        assert!(
            out.ends_with("doctor: 12 ok, 1 warnings, 1 failures\n"),
            "{out}"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn hooks_calling_another_binary_than_paths_fail() {
        let m = machine(&ALL);
        let old = m.dir.path().join("old/loopherd");
        write_hooks(&m.install.settings, &old, &ALL[..1]);
        let mut settings: Value =
            serde_json::from_slice(&std::fs::read(&m.install.settings).unwrap()).unwrap();
        let path_exe = m.install.on_path.clone().unwrap();
        let ours = |sub: &str| crate::install_hook::hook_command(&path_exe, sub).unwrap();
        for (event, sub) in &EVENTS[1..] {
            settings["hooks"][event] = group(event, &ours(sub));
        }
        std::fs::write(&m.install.settings, settings.to_string()).unwrap();
        let (out, code) = run(&m, &herdr());
        assert_eq!(
            out,
            format!(
                "failure hook binary: hooks call {}, not the loopherd on PATH ({}); \
                 fix: loopherd install-hook\n\
                 doctor: 20 ok, 0 warnings, 1 failures\n",
                old.display(),
                path_exe.display()
            )
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_stale_loopherd_first_on_path_names_the_running_binary_in_the_fix() {
        let mut m = machine(&ALL);
        let stale = m.dir.path().join("cargo/bin/loopherd");
        m.install.on_path = Some(stale.clone());
        let running = m.install.running.clone();
        let (out, code) = run(&m, &herdr());
        assert_eq!(
            out,
            format!(
                "failure hook binary: hooks call {running}, not the loopherd on PATH ({stale}); \
                 fix: put {running_dir} before {stale_dir} on PATH, then '{running}' install-hook\n\
                 warning running binary: this is {running}, not the loopherd on PATH ({stale}); \
                 fix: run the loopherd on PATH\n\
                 doctor: 19 ok, 1 warnings, 1 failures\n",
                running = running.display(),
                stale = stale.display(),
                running_dir = running.parent().unwrap().display(),
                stale_dir = stale.parent().unwrap().display(),
            )
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn no_loopherd_on_path_fails() {
        let mut m = machine(&ALL);
        m.install.on_path = None;
        let (out, code) = run(&m, &herdr());
        assert!(
            out.starts_with(
                "failure hook binary: no loopherd on PATH; \
                 fix: install loopherd on PATH, then loopherd install-hook\n"
            ),
            "{out}"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn running_another_binary_than_paths_warns() {
        let mut m = machine(&ALL);
        let dev = m.dir.path().join("target/debug/loopherd");
        m.install.running = dev.clone();
        let (out, code) = run(&m, &herdr());
        assert_eq!(
            out,
            format!(
                "warning running binary: this is {}, not the loopherd on PATH ({}); \
                 fix: run the loopherd on PATH\n\
                 doctor: 20 ok, 1 warnings, 0 failures\n",
                dev.display(),
                m.install.on_path.as_ref().unwrap().display()
            )
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn the_same_binary_through_a_symlink_is_paths() {
        let mut m = machine(&ALL);
        let real = m.install.running.clone();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        let link = m.dir.path().join("loopherd");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        m.install.on_path = Some(link);
        assert_eq!(run(&m, &herdr()).1, 0);
        assert!(run(&m, &herdr()).0.starts_with("doctor: 21 ok"));
    }

    #[test]
    fn an_unreachable_herdr_fails_naming_its_socket() {
        let m = machine(&ALL);
        let herdr = herdr();
        herdr.set_unreachable(true);
        let (out, code) = run(&m, &herdr);
        assert_eq!(
            out,
            "failure herdr: no herdr server answers on /run/fake/herdr.sock; fix: herdr\n\
             doctor: 18 ok, 0 warnings, 1 failures\n"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_herdr_older_than_min_herdr_fails() {
        let m = machine(&ALL);
        for (version, ok) in [
            ("0.9.4", false),
            ("0.8.12", false),
            ("0.9.5", true),
            ("0.9.10", true),
            ("1.0.0-rc.1", true),
        ] {
            let mut herdr = herdr();
            herdr.version = version.into();
            let (out, code) = run(&m, &herdr);
            match ok {
                true => assert_eq!(code, 0, "{version}: {out}"),
                false => assert_eq!(
                    out,
                    format!(
                        "failure herdr version: {version} is older than {MIN_HERDR}; \
                         fix: upgrade herdr to {MIN_HERDR} or later and restart its server\n\
                         doctor: 20 ok, 0 warnings, 1 failures\n"
                    )
                ),
            }
        }
    }

    #[test]
    fn verbose_lists_every_check() {
        let m = machine(&ALL);
        let checks = m.checks(None, &herdr()).unwrap();
        let exe = m.install.running.display();
        let dir = m.dir.path().display();
        let settings = m.install.settings.display();
        let config = m.config().display().to_string();
        assert_eq!(
            text(&checks, true),
            format!(
                "ok Stop hook: in {settings}\n\
                 ok StopFailure hook: in {settings}\n\
                 ok SessionStart hook: in {settings}\n\
                 ok PreToolUse hook: in {settings}\n\
                 ok UserPromptSubmit hook: in {settings}\n\
                 ok SubagentStart hook: in {settings}\n\
                 ok SubagentStop hook: in {settings}\n\
                 ok PermissionRequest hook: in {settings}\n\
                 ok hook binary: hooks call {exe}\n\
                 ok skill: {dir}/skills/loopherd links to {dir}/.agents/skills/loopherd/SKILL.md\n\
                 ok running binary: {exe}\n\
                 ok claude login: logged in\n\
                 ok sandbox: can start\n\
                 ok herdr: answers on /run/fake/herdr.sock\n\
                 ok herdr version: 0.9.5\n\
                 ok herdr plugin: {VERSION}, enabled\n\
                 ok install record: {dir}/config/install.toml\n\
                 ok config: {config}\n\
                 ok lead defaults: set in {config}\n\
                 ok context limits: set in {config}\n\
                 ok ledger: 0 entries\n\
                 doctor: 21 ok, 0 warnings, 0 failures\n"
            )
        );
    }

    #[test]
    fn json_gives_every_check_and_the_counts() {
        let m = machine(&without("UserPromptSubmit"));
        let checks = m.checks(None, &herdr()).unwrap();
        let data: Value = serde_json::from_str(&json(&checks)).unwrap();
        assert_eq!(
            (&data["ok"], &data["warnings"], &data["failures"]),
            (&json!(20), &json!(2), &json!(0))
        );
        assert_eq!(data["checks"].as_array().unwrap().len(), 22);
        assert_eq!(
            data["checks"][4],
            json!({
                "name": "UserPromptSubmit hook",
                "status": "warning",
                "detail": format!("not in {}", m.install.settings.display()),
                "fix": "loopherd install-hook",
            })
        );
        assert_eq!(data["checks"][0]["fix"], Value::Null);
    }

    #[test]
    fn a_settings_path_with_spaces_and_quotes_is_quoted_in_the_fix() {
        let mut m = machine(&ALL[..3]);
        m.install.settings = m.dir.path().join("a dir/it's.json");
        m.install.settings_given = true;
        let (out, _) = run(&m, &herdr());
        let quoted = format!("'{}/a dir/it'\\''s.json'", m.dir.path().display());
        assert!(
            out.contains(&format!("fix: loopherd install-hook --settings {quoted}\n")),
            "{out}"
        );
    }

    #[test]
    fn a_tool_hook_under_another_matcher_than_bash_is_missing() {
        let m = machine(&ALL);
        let mut settings: Value =
            serde_json::from_slice(&std::fs::read(&m.install.settings).unwrap()).unwrap();
        settings["hooks"]["PreToolUse"][0]["matcher"] = json!("Edit");
        std::fs::write(&m.install.settings, settings.to_string()).unwrap();
        let (out, code) = run(&m, &herdr());
        assert!(out.starts_with("failure PreToolUse hook: not in "), "{out}");
        assert_eq!(code, 1);
    }

    #[test]
    fn the_users_own_hooks_are_neither_ours_nor_a_binary_to_check() {
        let m = machine(&ALL[1..]);
        let mut settings: Value =
            serde_json::from_slice(&std::fs::read(&m.install.settings).unwrap()).unwrap();
        let theirs = json!({"type": "command", "command": "'/usr/bin/notify-send' done"});
        settings["hooks"]["Stop"] = json!([{"hooks": [theirs]}]);
        settings["hooks"]["StopFailure"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(theirs);
        std::fs::write(&m.install.settings, settings.to_string()).unwrap();
        let (out, code) = run(&m, &herdr());
        assert_eq!(
            out,
            format!(
                "failure Stop hook: not in {}; fix: loopherd install-hook\n\
                 doctor: 20 ok, 0 warnings, 1 failures\n",
                m.install.settings.display()
            )
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_hook_calling_a_relative_loopherd_fails() {
        let m = machine(&ALL);
        let mut settings: Value =
            serde_json::from_slice(&std::fs::read(&m.install.settings).unwrap()).unwrap();
        settings["hooks"]["Stop"][0]["hooks"][0]["command"] = json!("'loopherd' stop-hook || true");
        std::fs::write(&m.install.settings, settings.to_string()).unwrap();
        let (out, code) = run(&m, &herdr());
        assert!(
            out.starts_with("failure hook binary: hooks call loopherd, not the loopherd on PATH"),
            "{out}"
        );
        assert_eq!(code, 1);
    }

    const VERSION: &str = env!("CARGO_PKG_VERSION");

    fn plugin(enabled: bool, version: &str, linked: Option<&str>) -> Option<Plugin> {
        Some(Plugin {
            enabled,
            version: version.into(),
            linked: linked.map(PathBuf::from),
            repo: linked.is_none().then(|| "junderdo/loopherd".into()),
            pinned: None,
        })
    }

    fn installed_from(repo: &str, pinned: Option<&str>, version: &str) -> Option<Plugin> {
        Some(Plugin {
            repo: Some(repo.into()),
            pinned: pinned.map(String::from),
            ..plugin(true, version, None).unwrap()
        })
    }

    fn with_plugin(plugin: Option<Plugin>, verbose: bool) -> (String, i32) {
        let m = machine(&ALL);
        let mut herdr = herdr();
        herdr.loopherd_plugin = plugin;
        let checks = m.checks(None, &herdr).unwrap();
        (text(&checks, verbose), exit_code(&checks))
    }

    #[test]
    fn a_missing_plugin_warns_naming_plugin_install_and_exits_0() {
        assert_eq!(
            with_plugin(None, false),
            (
                "warning herdr plugin: loopherd's herdr plugin isn't installed, so its \
                 actions, popups and event hooks are unavailable; \
                 fix: herdr plugin install junderdo/loopherd/herdr-plugin\n\
                 doctor: 20 ok, 1 warnings, 0 failures\n"
                    .into(),
                0
            )
        );
    }

    #[test]
    fn a_disabled_plugin_warns_naming_plugin_enable() {
        assert_eq!(
            with_plugin(plugin(false, VERSION, None), false),
            (
                "warning herdr plugin: loopherd's herdr plugin is disabled, so its \
                 actions, popups and event hooks are unavailable; \
                 fix: herdr plugin enable loopherd\n\
                 doctor: 20 ok, 1 warnings, 0 failures\n"
                    .into(),
                0
            )
        );
    }

    #[test]
    fn a_plugin_at_another_version_than_loopherd_warns() {
        let (out, code) = with_plugin(plugin(true, "0.0.1", None), false);
        assert_eq!(
            out,
            format!(
                "warning herdr plugin: plugin 0.0.1 differs from loopherd {VERSION}; \
                 fix: herdr plugin update loopherd\n\
                 doctor: 20 ok, 1 warnings, 0 failures\n"
            )
        );
        assert_eq!(code, 0);
        let (out, _) = with_plugin(plugin(true, "0.0.1", Some("/src/herdr-plugin")), false);
        assert!(
            out.starts_with(&format!(
                "warning herdr plugin: plugin 0.0.1 differs from loopherd {VERSION}; \
                 fix: bring the linked plugin at /src/herdr-plugin to loopherd {VERSION}\n"
            )),
            "{out}"
        );
    }

    #[test]
    fn a_plugin_pinned_to_another_release_names_installing_over_it_at_this_one() {
        // GitHub's names ignore case, and herdr keeps them as typed.
        for repo in ["junderdo/loopherd", "Junderdo/LoopHerd"] {
            let (out, code) = with_plugin(installed_from(repo, Some("v0.0.1"), "0.0.1"), false);
            assert_eq!(
                out,
                format!(
                    "warning herdr plugin: plugin 0.0.1 differs from loopherd {VERSION}; \
                     fix: {PLUGIN_INSTALL} --ref v{VERSION}\n\
                     doctor: 20 ok, 1 warnings, 0 failures\n"
                )
            );
            assert_eq!(code, 0);
        }
    }

    #[test]
    fn a_plugin_from_another_repo_is_never_replaced_with_ours() {
        for pinned in [None, Some("v0.0.1")] {
            let (out, _) = with_plugin(installed_from("someone/loopherd", pinned, "0.0.1"), false);
            assert!(
                out.starts_with(&format!(
                    "warning herdr plugin: plugin 0.0.1 differs from loopherd {VERSION}; \
                     fix: herdr plugin update loopherd\n"
                )),
                "{out}"
            );
        }
    }

    #[test]
    fn a_plugin_newer_than_loopherd_names_updating_loopherd() {
        for linked in [None, Some("/src/herdr-plugin")] {
            let (out, code) = with_plugin(plugin(true, "999.0.0", linked), false);
            assert_eq!(
                out,
                format!(
                    "warning herdr plugin: plugin 999.0.0 differs from loopherd {VERSION}; \
                     fix: update loopherd to 999.0.0\n\
                     doctor: 20 ok, 1 warnings, 0 failures\n"
                )
            );
            assert_eq!(code, 0);
        }
    }

    /// Doctor's checks with the latest release looked up as `latest`, and
    /// how many times it was asked.
    fn with_release(m: &mut Machine, latest: Result<&str, &str>) -> (Vec<Check>, usize) {
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let (latest, counter) = (
            latest.map(String::from).map_err(String::from),
            asked.clone(),
        );
        m.install.latest_release = Some(Box::new(move || {
            counter.set(counter.get() + 1);
            latest.clone().map_err(anyhow::Error::msg)
        }));
        let checks = m.checks(None, &herdr()).unwrap();
        (checks, asked.get())
    }

    fn release_line(checks: &[Check]) -> Option<String> {
        let all = text(checks, true);
        all.lines()
            .find(|l| l.contains(" release: "))
            .map(String::from)
    }

    #[test]
    fn a_newer_release_warns_naming_both_versions_and_the_update() {
        let mut m = machine(&ALL);
        let (checks, _) = with_release(&mut m, Ok("v999.0.0"));
        assert_eq!(
            release_line(&checks).unwrap(),
            format!(
                "warning release: loopherd v999.0.0 is out, this is {VERSION}; \
                 fix: loopherd update, then any herdr plugin command it prints"
            )
        );
        assert!(text(&checks, false).ends_with("doctor: 21 ok, 1 warnings, 0 failures\n"));
        assert_eq!(exit_code(&checks), 0);
        let data: Value = serde_json::from_str(&json(&checks)).unwrap();
        let release = data["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "release")
            .unwrap();
        assert_eq!(release["status"], "warning");
        assert_eq!(
            release["fix"],
            "loopherd update, then any herdr plugin command it prints"
        );
    }

    #[test]
    fn the_same_or_an_older_release_is_ok() {
        for latest in [format!("v{VERSION}"), "v0.0.1".into()] {
            let mut m = machine(&ALL);
            let (checks, _) = with_release(&mut m, Ok(&latest));
            assert_eq!(
                release_line(&checks).unwrap(),
                format!("ok release: {VERSION}, latest release {latest}")
            );
            assert_eq!(
                text(&checks, false),
                "doctor: 22 ok, 0 warnings, 0 failures\n"
            );
        }
    }

    #[test]
    fn a_failed_release_lookup_says_nothing() {
        let mut m = machine(&ALL);
        let (checks, asked) = with_release(&mut m, Err("curl: (6) Could not resolve host"));
        assert_eq!(asked, 1);
        assert_eq!(release_line(&checks), None);
        assert_eq!(
            text(&checks, false),
            "doctor: 21 ok, 0 warnings, 0 failures\n"
        );
    }

    #[test]
    fn release_check_false_skips_the_lookup_even_in_a_config_that_fails_to_load() {
        for rest in ["", "[shepherd]\nbogus = 1\n"] {
            let mut m = machine(&ALL);
            std::fs::write(
                m.config(),
                format!("{CONFIG}[doctor]\nrelease_check = false\n{rest}"),
            )
            .unwrap();
            let (checks, asked) = with_release(&mut m, Ok("v999.0.0"));
            assert_eq!(asked, 0, "{rest}");
            assert_eq!(release_line(&checks), None);
        }
    }

    #[test]
    fn a_config_toml_that_doesnt_parse_skips_the_lookup_since_it_may_opt_out() {
        let mut m = machine(&ALL);
        std::fs::write(m.config(), "[doctor\nrelease_check = false\n").unwrap();
        let (checks, asked) = with_release(&mut m, Ok("v999.0.0"));
        assert_eq!(asked, 0);
        assert_eq!(release_line(&checks), None);
    }

    #[test]
    fn a_missing_config_toml_still_makes_the_lookup() {
        let mut m = machine(&ALL);
        std::fs::remove_file(m.config()).unwrap();
        let (checks, asked) = with_release(&mut m, Ok("v999.0.0"));
        assert_eq!(asked, 1);
        assert!(
            release_line(&checks)
                .unwrap()
                .starts_with("warning release: loopherd v999.0.0 is out")
        );
    }

    #[test]
    fn config_and_state_that_cannot_be_found_skip_the_lookup_since_config_may_opt_out() {
        let mut m = machine(&ALL);
        m.setup = Err(crate::dirs::Unset::Home.into());
        let (checks, asked) = with_release(&mut m, Ok("v999.0.0"));
        assert_eq!(asked, 0);
        assert_eq!(release_line(&checks), None);
    }

    #[test]
    fn native_windows_makes_no_lookup_since_update_cant_run_there() {
        let mut m = machine(&ALL);
        m.install.native_windows = true;
        let (checks, asked) = with_release(&mut m, Ok("v999.0.0"));
        assert_eq!(asked, 0);
        assert_eq!(release_line(&checks), None);
    }

    #[test]
    fn a_source_install_is_compared_by_its_cargo_version() {
        let mut m = machine(&ALL);
        std::fs::write(
            m.dir.path().join("config/install.toml"),
            "kind = \"source\"\ncheckout = \"/src/loopherd\"\n",
        )
        .unwrap();
        let (checks, _) = with_release(&mut m, Ok("v999.0.0"));
        assert_eq!(
            release_line(&checks).unwrap(),
            format!(
                "warning release: loopherd v999.0.0 is out, this is {VERSION}; \
                 fix: loopherd update, then any herdr plugin command it prints"
            )
        );
    }

    #[test]
    fn a_sound_plugin_is_listed_only_with_verbose() {
        let (out, _) = with_plugin(plugin(true, VERSION, None), true);
        assert!(
            out.contains(&format!("ok herdr plugin: {VERSION}, enabled\n")),
            "{out}"
        );
        let (out, _) = with_plugin(plugin(true, VERSION, Some("/src/herdr-plugin")), true);
        assert!(
            out.contains(&format!(
                "ok herdr plugin: {VERSION}, enabled, linked from /src/herdr-plugin\n"
            )),
            "{out}"
        );
    }

    fn herdr_failure(server: Server) -> String {
        let m = machine(&ALL);
        let mut herdr = herdr();
        herdr.server = Some(server);
        let (out, code) = run(&m, &herdr);
        assert_eq!(code, 1, "{out}");
        out.lines().next().unwrap().to_string()
    }

    #[test]
    fn a_herdr_that_does_not_answer_in_time_fails_naming_the_deadline() {
        let socket = Some(PathBuf::from("/run/wedged.sock"));
        assert_eq!(
            herdr_failure(Server::NoAnswer { socket }),
            "failure herdr: herdr didn't answer on /run/wedged.sock within 5s; \
             fix: restart herdr's server"
        );
        assert_eq!(
            herdr_failure(Server::NoAnswer { socket: None }),
            "failure herdr: herdr didn't answer on herdr's default socket within 5s; \
             fix: restart herdr's server"
        );
    }

    #[test]
    fn a_herdr_without_a_version_fails_saying_so() {
        let socket = Some(PathBuf::from("/run/s.sock"));
        assert_eq!(
            herdr_failure(Server::Running {
                socket,
                version: None
            }),
            "failure herdr version: herdr's server didn't report a version; \
             fix: upgrade herdr to 0.9.5 or later and restart its server"
        );
    }

    fn problems(m: &Machine, herdr: &FakeHerdr) -> Vec<String> {
        problems_on(m, None, herdr)
    }

    /// An env giving `claude` as `CLAUDE_CODE_TMPDIR` and `os` as `TMPDIR`, so
    /// no fixture's temp dir depends on where the test process runs.
    fn temp_env(claude: &Path, os: &Path) -> fn(&str) -> Option<std::ffi::OsString> {
        crate::test_fakes::fake_env(&[("CLAUDE_CODE_TMPDIR", claude), ("TMPDIR", os)])
    }

    /// The open temp dirs under `claude` and `os`, as the mismatch message
    /// shows them: two once `claude-<uid>` is too long for a command.
    fn open_roots_shown(claude: &Path, os: &Path) -> String {
        crate::sandbox::open_temp_roots(claude.to_path_buf(), os.to_path_buf())
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(" and ")
    }

    /// Each warning and failure line, without the summary.
    fn problems_on(m: &Machine, herd: Option<&str>, herdr: &FakeHerdr) -> Vec<String> {
        let (out, _) = run_on(m, herd, herdr);
        out.lines()
            .filter(|l| !l.starts_with("doctor: ") && !l.starts_with("info "))
            .map(str::to_string)
            .collect()
    }

    fn member(name: &str, herd: &str, pane: &str, socket: Option<&str>) -> AgentRecord {
        serde_json::from_value(json!({
            "name": name, "pane_id": pane, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-11-01T00:00:00Z", "herd": herd, "socket": socket,
        }))
        .unwrap()
    }

    #[test]
    fn a_joined_machine_with_a_live_member_of_its_own_fails_until_loopherd_host_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut ledger = FileLedger::hosted(path, Some("laptop".into()));
        let own = AgentRecord {
            host: Some("laptop".into()),
            ..member("pr-7", "alpha", "w1:p1", None)
        };
        ledger.record(own).unwrap();

        let stopped = joined_host_check(&ledger, &[], Ok(Running::No)).unwrap();
        let running = joined_host_check(&ledger, &[], Ok(Running::Yes)).unwrap();

        assert_eq!(stopped.status, Status::Failure, "{}", stopped.detail);
        assert_eq!(stopped.fix.as_deref(), Some("loopherd host"));
        assert_eq!(running.status, Status::Ok, "{}", running.detail);
    }

    #[test]
    fn the_host_check_of_a_machine_that_shares_and_follows_covers_both_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut ledger = FileLedger::hosted(path, Some("laptop".into()));
        let shared = ["zeta".to_string()];
        let checked = |ledger: &FileLedger, running| {
            let check = joined_host_check(ledger, &shared, Ok(running)).unwrap();
            (check.status, check.detail)
        };

        let (status, detail) = checked(&ledger, Running::No);
        assert_eq!(status, Status::Failure);
        assert!(detail.starts_with("this machine shares zeta"), "{detail}");
        // Publishing is all there is to do.
        assert_eq!(checked(&ledger, Running::OneJob).0, Status::Ok);

        let own = AgentRecord {
            host: Some("laptop".into()),
            ..member("pr-7", "alpha", "w1:p1", None)
        };
        ledger.record(own).unwrap();
        let (status, detail) = checked(&ledger, Running::No);
        assert_eq!(status, Status::Failure);
        assert!(detail.contains("1 members run here"), "{detail}");
        assert!(detail.contains("shares zeta"), "{detail}");
        let (status, detail) = checked(&ledger, Running::OneJob);
        assert_eq!(status, Status::Failure);
        assert!(detail.contains("older one"), "{detail}");
        let both = "loopherd host sends the writes of 1 members here and publishes zeta";
        assert_eq!(checked(&ledger, Running::Yes), (Status::Ok, both.into()));
    }

    #[test]
    fn each_write_the_authority_refused_from_the_outbox_is_its_own_warning() {
        let refused = vec![
            "herd alpha, 2026-12-19T00:00:00Z: write \"laptop-x-1\" refused".to_string(),
            "herd beta, 2026-12-19T00:00:01Z: write \"laptop-x-2\" refused".to_string(),
        ];

        let checks = refused_writes_checks(refused.clone());

        let details: Vec<&str> = checks.iter().map(|c| c.detail.as_str()).collect();
        assert_eq!(details, refused);
        assert!(checks.iter().all(|c| c.status == Status::Warning));
        assert!(checks[0].fix.as_deref().unwrap().contains("loopherd host"));
    }

    #[test]
    fn a_joined_machine_counts_only_the_members_stamped_with_its_label() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut ledger = FileLedger::hosted(path, Some("laptop".into()));
        ledger
            .record(member("pr-1", "alpha", "w1:p1", None))
            .unwrap();

        assert!(joined_host_check(&ledger, &[], Ok(Running::No)).is_none());

        let own = AgentRecord {
            host: Some("laptop".into()),
            ..member("pr-7", "alpha", "w1:p2", None)
        };
        ledger.record(own).unwrap();
        let stopped = joined_host_check(&ledger, &[], Ok(Running::No)).unwrap();
        assert!(
            stopped.detail.starts_with("1 members run here"),
            "{}",
            stopped.detail
        );
    }

    #[test]
    fn a_joined_machine_whose_members_are_retired_needs_no_loopherd_host() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut ledger = FileLedger::hosted(path, Some("laptop".into()));
        let retired = AgentRecord {
            host: Some("laptop".into()),
            retired: true,
            ..member("pr-7", "alpha", "w1:p1", None)
        };
        ledger.record(retired).unwrap();

        assert!(joined_host_check(&ledger, &[], Ok(Running::No)).is_none());
    }

    #[test]
    fn a_joined_machine_warns_of_each_lead_of_its_own_whose_herd_no_shepherd_watches_here() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.json");
        let mut ledger = FileLedger::hosted(path, Some("laptop".into()));
        let lead = |name: &str, herd: &str, host: &str| AgentRecord {
            host: Some(host.into()),
            role: Some(crate::ledger::Role::Lead),
            ..member(name, herd, "w1:p1", None)
        };
        let retired = AgentRecord {
            retired: true,
            ..lead("lead-gamma-laptop", "gamma", "laptop")
        };
        for record in [
            lead("lead-alpha-laptop", "alpha", "laptop"),
            lead("lead-beta-laptop", "beta", "laptop"),
            lead("lead-delta", "delta", "desktop"),
            retired,
            AgentRecord {
                host: Some("laptop".into()),
                ..member("pr-7", "epsilon", "w1:p2", None)
            },
        ] {
            ledger.record(record).unwrap();
        }

        let checks = joined_lead_watch_checks(&ledger, &|herd| Ok(herd == "beta"));

        assert_eq!(checks.len(), 1, "{checks:#?}");
        assert_eq!(checks[0].name, "herd alpha shepherd");
        assert_eq!(checks[0].status, Status::Warning);
        assert!(
            checks[0]
                .detail
                .starts_with("lead-alpha-laptop leads alpha here"),
            "{}",
            checks[0].detail
        );
    }

    /// GitHub's answer to whether a token may push, and each `(slug, token)` it was asked.
    struct FakePush {
        answer: std::result::Result<bool, String>,
        asked: std::cell::RefCell<Vec<(String, String)>>,
    }

    impl PushAccess for FakePush {
        fn can_push(&self, slug: &str, token: &str) -> Result<bool> {
            self.asked.borrow_mut().push((slug.into(), token.into()));
            self.answer.clone().map_err(anyhow::Error::msg)
        }
    }

    fn github_says(answer: std::result::Result<bool, &str>) -> FakePush {
        FakePush {
            answer: answer.map_err(String::from),
            asked: Default::default(),
        }
    }

    /// A machine labelled `laptop`, joined to an authority, whose `config.toml`
    /// ends with `rest`; herd `h` has a clone of acme/widgets here, and its
    /// template pushes as `push`. gh holds a token only for lapuser.
    struct JoinedLaptop {
        _dir: tempfile::TempDir,
        paths: Paths,
        ledger: FileLedger,
        repo: PathBuf,
    }

    fn joined_laptop(rest: &str, push: &str) -> JoinedLaptop {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("widgets");
        std::fs::create_dir_all(&repo).unwrap();
        let origin = "git@github.com:acme/widgets.git";
        for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
            let git = Command::new("git").args(args).current_dir(&repo).output();
            assert!(git.unwrap().status.success());
        }
        let paths = Paths {
            gh_token: |login| Ok((login == "lapuser").then(|| "lapuser-token".into())),
            ..Paths::under(dir.path())
        };
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        let herd = format!(
            "repo = \"/desktop/widgets\"\n[template.issue]\nparams = []\n\
             prompt = \"Push as {push}.\"\n\
             merged = \"GH_TOKEN=$(gh auth token --user acme) gh pr list\"\n"
        );
        std::fs::write(paths.herds_dir().join("h.toml"), herd).unwrap();
        let config = format!("authority = \"https://desk.lan:7443\"\nhost = \"laptop\"\n{rest}",);
        std::fs::write(paths.config_dir().join("config.toml"), config).unwrap();
        let ledger = FileLedger::hosted(dir.path().join("ledger.json"), Some("laptop".into()));
        JoinedLaptop {
            _dir: dir,
            paths,
            ledger,
            repo,
        }
    }

    impl JoinedLaptop {
        /// `[repos] h` naming this machine's clone, then `rest`.
        fn with_repo(rest: &str, push: &str) -> JoinedLaptop {
            let laptop = joined_laptop("", push);
            let repos = format!(
                "[repos]\nh = {:?}\n{rest}",
                laptop.repo.display().to_string()
            );
            let config = laptop.paths.config_dir().join("config.toml");
            let text = std::fs::read_to_string(&config).unwrap();
            std::fs::write(&config, format!("{text}{repos}")).unwrap();
            laptop
        }

        fn checks(&self, github: &FakePush) -> Vec<Check> {
            joined_account_checks(&self.paths, &self.ledger, None, github)
        }
    }

    #[test]
    fn a_joined_host_whose_gh_lacks_the_herds_account_fails() {
        let laptop = JoinedLaptop::with_repo("", "{gh_account}");

        let checks = laptop.checks(&github_says(Ok(true)));

        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "herd h gh account");
        assert_eq!(checks[0].status, Status::Failure);
        assert_eq!(
            checks[0].detail,
            "acme isn't logged in to gh on laptop; run gh auth login, \
             or set [gh_accounts] h in config.toml"
        );
    }

    #[test]
    fn a_joined_host_whose_gh_cant_be_asked_fails_without_blaming_the_login() {
        let mut laptop = JoinedLaptop::with_repo("", "{gh_account}");
        laptop.paths.gh_token = |_| anyhow::bail!("no GitHub CLI (gh) on PATH");

        let checks = laptop.checks(&github_says(Ok(true)));

        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "herd h gh account");
        assert_eq!(checks[0].status, Status::Failure);
        assert_eq!(
            checks[0].detail,
            "couldn't ask gh on laptop for acme's token: no GitHub CLI (gh) on PATH"
        );
        assert_eq!(
            checks[0].fix.as_deref(),
            Some("check gh auth token --user acme answers on laptop")
        );
    }

    #[test]
    fn a_joined_host_whose_account_can_push_passes_having_asked_as_its_token() {
        let laptop = JoinedLaptop::with_repo("[gh_accounts]\nh = \"lapuser\"\n", "{gh_account}");
        let github = github_says(Ok(true));

        let checks = laptop.checks(&github);

        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Ok, "{}", checks[0].detail);
        assert_eq!(
            *github.asked.borrow(),
            [("acme/widgets".to_string(), "lapuser-token".to_string())]
        );
    }

    #[test]
    fn a_joined_host_whose_account_cant_push_warns_to_add_a_collaborator() {
        let laptop = JoinedLaptop::with_repo("[gh_accounts]\nh = \"lapuser\"\n", "{gh_account}");

        let checks = laptop.checks(&github_says(Ok(false)));

        assert_eq!(checks[0].name, "herd h gh account");
        assert_eq!(checks[0].status, Status::Warning);
        assert_eq!(
            checks[0].detail,
            "lapuser can't push to acme/widgets; add them as a collaborator \
             (forks aren't supported, D350)"
        );
    }

    #[test]
    fn a_joined_host_that_cant_ask_github_warns_so() {
        let laptop = JoinedLaptop::with_repo("[gh_accounts]\nh = \"lapuser\"\n", "{gh_account}");

        let checks = laptop.checks(&github_says(Err("HTTP 502")));

        assert_eq!(checks[0].status, Status::Warning);
        assert_eq!(
            checks[0].detail,
            "couldn't ask GitHub whether lapuser can push to acme/widgets: HTTP 502"
        );
    }

    #[test]
    fn a_herd_with_a_live_member_here_is_checked_without_a_config_entry() {
        let laptop = joined_laptop("", "{gh_account}");
        let mut ledger = laptop.ledger;
        let own = AgentRecord {
            host: Some("laptop".into()),
            ..member("issue-7", "h", "w1:p1", None)
        };
        ledger.record(own).unwrap();
        let laptop = JoinedLaptop { ledger, ..laptop };

        let checks = laptop.checks(&github_says(Ok(true)));

        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Failure, "{}", checks[0].detail);
    }

    #[test]
    fn a_joined_host_skips_herds_not_set_up_here_and_prompts_without_the_placeholder() {
        let unset = joined_laptop("", "{gh_account}");
        let elsewhere = joined_laptop("", "{gh_account}");
        let mut ledger = elsewhere.ledger;
        let away = AgentRecord {
            host: Some("desktop".into()),
            ..member("issue-7", "h", "w1:p1", None)
        };
        ledger.record(away).unwrap();
        let elsewhere = JoinedLaptop {
            ledger,
            ..elsewhere
        };
        let literal = JoinedLaptop::with_repo("", "acme");

        for laptop in [unset, elsewhere, literal] {
            assert!(laptop.checks(&github_says(Ok(true))).is_empty());
        }
    }

    #[test]
    fn a_machine_not_joined_has_no_gh_account_checks() {
        let laptop = JoinedLaptop::with_repo("", "{gh_account}");
        let config = laptop.paths.config_dir().join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            text.replace("authority = \"https://desk.lan:7443\"\n", ""),
        )
        .unwrap();

        assert!(laptop.checks(&github_says(Ok(true))).is_empty());
    }

    #[test]
    fn a_config_that_does_not_load_fails_naming_the_file_and_error() {
        let m = machine(&ALL);
        let config = m.config();
        for (text, error) in [
            ("context_window = [", "TOML parse error"),
            ("colour = 1\n", "unknown field `colour`"),
            (
                "context_window = 5\n",
                "context_window must be at least 10000, got 5",
            ),
        ] {
            std::fs::write(&config, text).unwrap();
            let (out, code) = run(&m, &herdr());
            assert!(
                out.starts_with(&format!("failure config: {}: ", config.display())),
                "{out}"
            );
            assert!(out.contains(error), "{out}");
            let fix = format!("; fix: fix {} by hand\ndoctor: ", config.display());
            assert!(out.contains(&fix), "{out}");
            assert_eq!(code, 1);
        }
    }

    #[test]
    fn a_notify_table_that_does_not_load_fails_naming_the_file() {
        let m = machine(&ALL);
        let config = m.config();
        std::fs::write(
            &config,
            format!("{CONFIG}[notify]\nenabled = true\nloud = 1\n"),
        )
        .unwrap();
        let (out, code) = run(&m, &herdr());
        let line = out.lines().next().unwrap();
        assert!(
            line.starts_with(&format!("failure notify: {}: [notify]: ", config.display())),
            "{out}"
        );
        assert!(line.contains("unknown field `loud`"), "{out}");
        assert_eq!(code, 1);
    }

    #[test]
    fn a_missing_config_is_fine_but_its_unset_settings_warn_naming_setup() {
        let m = machine(&ALL);
        std::fs::remove_file(m.config()).unwrap();
        let config = m.config().display().to_string();
        assert_eq!(
            run(&m, &herdr()),
            (
                format!(
                    "warning context limits: unset in {config}; fix: loopherd setup\n\
                     doctor: 19 ok, 1 warnings, 0 failures\n"
                ),
                0
            )
        );
    }

    #[test]
    fn unset_lead_defaults_warn_only_while_some_herd_file_has_a_lead() {
        let m = machine(&ALL);
        std::fs::write(m.config(), "context_window = 200000\n").unwrap();
        let lead_defaults_lines = |m: &Machine| {
            let (out, _) = run(m, &herdr());
            out.lines()
                .filter(|l| l.contains("lead defaults"))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        m.herd_file("unled", "repo = \"/r\"\n");
        assert_eq!(lead_defaults_lines(&m), Vec::<String>::new());

        m.herd_file("led", "repo = \"/r\"\n[lead]\nprompt = \"go\"\n");

        assert_eq!(
            lead_defaults_lines(&m),
            vec![format!(
                "warning lead defaults: unset in {}; fix: loopherd setup",
                m.config().display()
            )]
        );
    }

    #[test]
    fn any_one_limit_set_counts_as_set() {
        let m = machine(&ALL);
        for limit in [
            "default_context_limit = 100000",
            "shepherd.context_limit = 100000",
        ] {
            std::fs::write(
                m.config(),
                format!("{limit}\n[lead_defaults]\nmerge = true\n"),
            )
            .unwrap();
            assert_eq!(problems(&m, &herdr()), Vec::<String>::new());
        }
    }

    #[test]
    fn an_invalid_herd_file_fails_with_the_line_herds_gives() {
        let m = machine(&ALL);
        m.herd("good");
        m.herd_file("bad", "repo = \"/r\"\ncolour = 1\n");
        let (herds, _) = crate::herd::herds(
            m.paths(),
            &crate::pause::FilePaused::new(&m.paths().paused),
            &m.install.settings,
            &|_| Ok(None),
        )
        .unwrap();
        let file = m.paths().herds_dir().join("bad.toml");
        let checks = m.checks(None, &herdr()).unwrap();
        let bad = checks.iter().find(|c| c.name == "herd bad").unwrap();
        assert_eq!(bad.status, Status::Failure);
        assert!(
            bad.detail.starts_with("invalid bad.toml: "),
            "{}",
            bad.detail
        );
        assert!(
            bad.detail.contains("unknown field `colour`"),
            "{}",
            bad.detail
        );
        assert!(bad.detail.contains('\n'), "a TOML error spans lines");
        assert!(herds.contains(&format!("{}\n", bad.detail)), "{herds}");
        let (out, code) = run(&m, &herdr());
        let fix = format!("; fix: fix {} by hand", file.display());
        let line = out.lines().next().unwrap();
        assert!(
            line.starts_with("failure herd bad: invalid bad.toml: TOML parse error"),
            "{out}"
        );
        assert!(line.ends_with(&fix), "{out}");
        assert_eq!(out.lines().count(), 2, "{out}");
        assert_eq!(code, 1);
    }

    #[test]
    fn a_credentials_herd_with_every_unix_socket_open_fails() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 unix_sockets = \"all\"\n",
                repo.to_str().unwrap()
            ),
        );

        let checks = m.checks(None, &herdr()).unwrap();

        let herd = checks.iter().find(|c| c.name == "herd h").unwrap();
        assert_eq!(herd.status, Status::Failure);
        assert!(
            herd.detail.starts_with(
                "invalid h.toml: lead: can't start with merge_guard = \"credentials\": \
                 unix_sockets = \"all\" opens"
            ),
            "{}",
            herd.detail
        );
    }

    fn everywhere(found: Result<Sockets, Unavailable>) -> Vec<SandboxProbe> {
        vec![SandboxProbe { repo: None, found }]
    }

    fn no_bubblewrap() -> Unavailable {
        Unavailable {
            why: "bubblewrap not installed".into(),
            fix: "install bubblewrap".into(),
        }
    }

    fn without_bubblewrap(m: &mut Machine) {
        m.install.sandboxes = everywhere(Err(no_bubblewrap()));
    }

    #[test]
    fn a_sandbox_that_cant_start_fails_naming_why_and_the_fix_while_a_herd_has_a_lead() {
        let mut m = machine(&ALL);
        without_bubblewrap(&mut m);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n",
                repo.to_str().unwrap()
            ),
        );
        assert_eq!(
            problems(&m, &herdr()),
            ["failure sandbox: can't start: bubblewrap not installed; fix: install bubblewrap"]
        );
    }

    /// `m` as native Windows, where Claude Code has no sandbox.
    fn on_windows(m: &mut Machine) {
        m.install.native_windows = true;
        m.install.sandboxes = everywhere(Err(crate::sandbox::no_windows_sandbox()));
        if let Ok(setup) = &mut m.setup {
            setup.paths.native_windows = true;
        }
    }

    /// Herd `h`, whose `[lead]` adds `lead`, with a lead `lead-h` running hook-only.
    fn windows_lead(m: &Machine, lead: &str) {
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\n{lead}\n",
                repo.to_str().unwrap()
            ),
        );
        let settings = crate::sandbox::settings_file(m.paths(), "lead-h");
        let mut running = member("lead-h", "h", "w1:p1", None);
        running.role = Some(crate::ledger::Role::Lead);
        running.claude_args = vec!["--settings".into(), settings.display().to_string()];
        running.unsandboxed = Some(crate::sandbox::no_windows_sandbox().why);
        m.ledger(&[running]);
    }

    /// The worktrees warning doctor gives on Windows for each of `herds` made by
    /// [`Machine::herd`], whose root is long only when the test's temp dir is long.
    fn long_root_warnings(m: &Machine, herds: &[&str]) -> Vec<String> {
        herds
            .iter()
            .filter_map(|herd| {
                let repo = m.dir.path().join(format!("repos/{herd}"));
                let slot = crate::worktree::worktree_path(&repo, "member");
                let root = slot.parent().unwrap().display().to_string();
                let length = root.chars().count();
                (length > LONG_WORKTREES_ROOT).then(|| {
                    format!(
                        "warning herd {herd} worktrees: {root} is {length} characters, over \
                         {LONG_WORKTREES_ROOT}: its members' clones sit under it, and Windows \
                         tools such as MSVC, Unreal's build tools and Git Bash stop at 260; fix: \
                         move the repo to a shorter path, then loopherd herd set {herd} repo \
                         '\"<path>\"'"
                    )
                })
            })
            .collect()
    }

    #[test]
    fn on_native_windows_the_sandbox_probes_give_way_to_one_fact() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        m.herd("h");

        let (out, _) = run(&m, &herdr());

        assert_eq!(problems(&m, &herdr()), long_root_warnings(&m, &["h"]));
        let sandbox: Vec<&str> = out.lines().filter(|l| l.contains(" sandbox:")).collect();
        assert_eq!(
            sandbox,
            [
                "info sandbox: no Claude Code sandbox on native Windows; members run with your \
              credentials"
            ]
        );
    }

    #[test]
    fn on_native_windows_a_hook_lead_is_not_told_to_switch_to_credentials() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"");

        let problems = problems(&m, &herdr());

        assert!(
            !problems.iter().any(|p| p.contains("merge_guard")),
            "{problems:?}"
        );
    }

    #[test]
    fn on_native_windows_prefer_leads_fold_into_the_no_sandbox_fact_without_warnings() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(
            &m,
            "sandbox = \"prefer\"\nunix_sockets = \"all\"\nweaker_network_isolation = true",
        );

        let (out, _) = run(&m, &herdr());

        let problems = problems(&m, &herdr());
        assert!(
            !problems.iter().any(|p| p.contains("sandbox")),
            "{problems:?}"
        );
        let sandbox: Vec<&str> = out.lines().filter(|l| l.contains(" sandbox:")).collect();
        assert_eq!(
            sandbox,
            [
                "info sandbox: no Claude Code sandbox on native Windows; leads and members run \
                 with your credentials and reach herdr's pipe"
            ]
        );
    }

    #[test]
    fn on_native_windows_a_lead_started_without_its_settings_warns_naming_revive() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"");
        let mut running = member("lead-h", "h", "w1:p1", None);
        running.role = Some(crate::ledger::Role::Lead);
        running.unsandboxed = Some(crate::sandbox::no_windows_sandbox().why);
        m.ledger(&[running]);

        let found: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning lead lead-h"))
            .collect();

        assert_eq!(
            found,
            [
                "warning lead lead-h: lead-h was started without its settings, so its \
                 permission rules don't hold and its loopherd commands skip its broker; fix: \
                 quit its Claude and run loopherd revive --name lead-h"
            ]
        );
    }

    #[test]
    fn on_native_windows_a_lead_started_with_its_settings_gets_no_warning() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"");

        let problems = problems(&m, &herdr());

        assert!(
            !problems
                .iter()
                .any(|p| p.starts_with("warning lead lead-h")),
            "{problems:?}"
        );
    }

    #[test]
    fn on_native_windows_settings_that_would_loosen_a_lead_s_sandbox_say_nothing() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"");
        user_settings(&m, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);

        let problems = problems(&m, &herdr());

        assert!(
            !problems.iter().any(|p| p.contains("herd h sandbox")),
            "{problems:?}"
        );
    }

    #[test]
    fn on_native_windows_a_herd_whose_lead_requires_the_sandbox_fails() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "");

        let found: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("herd h sandbox"))
            .collect();

        assert_eq!(
            found,
            [
                "failure herd h sandbox: require: Claude Code has no sandbox on native Windows, \
                 so its lead can't start; fix: loopherd herd set h lead.sandbox '\"prefer\"', \
                 or run the herd in WSL2"
            ]
        );
    }

    #[test]
    fn on_native_windows_a_herd_whose_lead_installs_fails() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"\ninstall = true");

        let found: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("herd h install"))
            .collect();

        assert_eq!(
            found,
            [
                "failure herd h install: lead-h can't start on native Windows with install = \
                 true, which runs a source install of loopherd that Windows doesn't have yet; \
                 fix: loopherd herd set h lead.install false"
            ]
        );
    }

    #[test]
    fn on_native_windows_a_credentials_herd_fails_before_its_lead_starts() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n\
                 merge_guard = \"credentials\"\n[worker]\nsandbox = \"require\"\n",
                repo.to_str().unwrap()
            ),
        );

        let found: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("herd h"))
            .collect();

        let mut expected = vec![
            "failure herd h merge_guard: lead-h can't start with merge_guard = \
             \"credentials\": Claude Code has no sandbox on native Windows, and without \
             its sandbox the lead could read your GitHub credentials; fix: loopherd herd \
             set h lead.merge_guard '\"hook\"', or run the herd in WSL2"
                .to_string(),
        ];
        expected.extend(long_root_warnings(&m, &["h"]));
        assert_eq!(found, expected);
    }

    #[test]
    fn on_native_windows_doctor_warns_while_long_paths_are_off() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        m.install.long_paths = Some(false);

        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning long paths: Windows refuses paths over 260 characters \
                 (LongPathsEnabled is 0), which a member's clone can reach; fix: set \
                 HKLM\\SYSTEM\\CurrentControlSet\\Control\\FileSystem\\LongPathsEnabled \
                 to 1 (as an administrator), then restart herdr"
            ]
        );

        m.install.long_paths = Some(true);
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());
    }

    #[test]
    fn on_native_windows_doctor_warns_about_a_herd_whose_worktrees_root_is_long() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        m.herd("short");
        let deep = m.dir.path().join(format!("repos/{}", "d".repeat(80)));
        std::fs::create_dir_all(deep.join(".git")).unwrap();
        let shallow = std::fs::read_to_string(m.paths().herds_dir().join("short.toml")).unwrap();
        let repo_line = shallow.lines().next().unwrap();
        m.herd_file(
            "deep",
            &shallow.replacen(
                repo_line,
                &format!("repo = {:?}", deep.to_str().unwrap()),
                1,
            ),
        );
        let root = crate::worktree::worktree_path(&deep, "b");
        let root = root.parent().unwrap().display().to_string();

        let mut expected = vec![format!(
            "warning herd deep worktrees: {root} is {} characters, over 80: its members' \
             clones sit under it, and Windows tools such as MSVC, Unreal's build tools and \
             Git Bash stop at 260; fix: move the repo to a shorter path, then loopherd herd \
             set deep repo '\"<path>\"'",
            root.chars().count()
        )];
        expected.extend(long_root_warnings(&m, &["short"]));
        assert_eq!(problems(&m, &herdr()), expected);

        m.install.native_windows = false;
        m.install.sandboxes = everywhere(Ok(Sockets::Blocked));
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());
    }

    #[test]
    fn on_native_windows_doctor_fails_without_git_bash_giving_the_lookups_remedy_once() {
        let mut m = machine(&ALL);
        let typo = m.dir.path().join("Gti").join("bin").join("bash.exe");
        let missing = crate::shell::find_git_bash(&crate::shell::BashSources {
            explicit: Some(typo.clone()),
            installs: vec![],
            path: None,
            default: m.dir.path().join("Git").join("bin").join("bash.exe"),
        })
        .unwrap_err();
        let remedy = missing.remedy;
        assert!(remedy.contains("in loopherd's own environment"), "{remedy}");
        m.install.git_bash = Some(Err(missing));

        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure git bash: CLAUDE_CODE_GIT_BASH_PATH is {}, which is not a file; \
                 fix: {remedy}",
                typo.display()
            )]
        );

        m.install.git_bash = Some(Ok(PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")));
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());
        let checks = m.checks(None, &herdr()).unwrap();
        let found = checks.iter().find(|c| c.name == "git bash").unwrap();
        assert_eq!(
            (found.status, found.detail.as_str()),
            (Status::Ok, r"C:\Program Files\Git\bin\bash.exe")
        );
    }

    #[test]
    fn doctor_warns_when_an_exe_beside_the_git_bash_named_without_one_runs_instead() {
        let mut m = machine(&ALL);
        let bash = m.dir.path().join("bash");
        let exe = m.dir.path().join("bash.exe");
        std::fs::write(&bash, "MZ").unwrap();
        m.install.git_bash = Some(Ok(bash.clone()));
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());

        std::fs::write(&exe, "MZ").unwrap();

        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "warning git bash: CLAUDE_CODE_GIT_BASH_PATH is {}, but Windows runs {} instead; \
                 fix: {}",
                bash.display(),
                exe.display(),
                crate::shell::FIX_SETTING
            )]
        );
    }

    #[test]
    fn inits_checks_fail_without_git_bash_as_doctors_do() {
        let mut m = machine(&ALL);
        let missing = crate::shell::NoGitBash {
            why: "Git Bash isn't installed".into(),
            remedy: "install Git for Windows",
        };
        m.install.git_bash = Some(Err(missing));

        assert_eq!(
            crate::start::warnings(&install_checks(&m.install, &herdr())),
            [
                "warning: git bash: Git Bash isn't installed; fix: install Git for Windows \
                 (`loopherd start` walks you through setup)"
            ]
        );
    }

    #[test]
    fn on_native_windows_start_names_each_setting_that_stops_a_lead_and_its_fix() {
        let mut m = machine(&ALL);
        m.install.native_windows = true;
        m.setup.as_mut().unwrap().paths.native_windows = true;
        let repo = m.herd("h");
        for (setting, fix) in [
            ("install = true", "lead.install false"),
            ("sandbox = \"require\"", "lead.sandbox '\"prefer\"'"),
            (
                "merge_guard = \"credentials\"",
                "lead.merge_guard '\"hook\"'",
            ),
        ] {
            m.herd_file(
                "h",
                &format!(
                    "repo = {:?}\n[lead]\nprompt = \"go\"\n{setting}\n[worker]\nsandbox = \"require\"\n",
                    repo.to_str().unwrap()
                ),
            );
            assert!(crate::sandbox::refuse_on_windows(m.paths(), "lead-h", "h").is_err());

            let mut out = vec![];
            let code = crate::start::failures(&m.checks(None, &herdr()).unwrap(), &mut out);

            let out = String::from_utf8(out).unwrap();
            assert_eq!(code.unwrap(), Some(1), "{setting}: {out}");
            assert!(
                out.contains(&format!("fix: loopherd herd set h {fix}")),
                "{setting}: {out}"
            );
        }
    }

    #[test]
    fn a_sandbox_that_cant_block_unix_sockets_fails_for_a_lead_that_would_be_refused() {
        let mut m = machine(&ALL);
        m.install.sandboxes = everywhere(Ok(Sockets::Open(Unavailable {
            why: "Claude Code finds no seccomp filter to block them with".into(),
            fix: "npm install -g @anthropic-ai/sandbox-runtime".into(),
        })));
        let repo = m.herd("h");
        let lead = |line: &str| {
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n{line}\n",
                repo.to_str().unwrap()
            )
        };
        let check = "sandbox: can't block Unix sockets: Claude Code finds no seccomp filter to \
                     block them with";
        let fix = "; fix: npm install -g @anthropic-ai/sandbox-runtime";

        m.herd_file("h", &lead(""));
        assert_eq!(problems(&m, &herdr()), [format!("failure {check}{fix}")]);

        m.herd_file("h", &lead("sandbox = \"prefer\""));
        let found = problems(&m, &herdr());
        assert!(
            found.contains(&format!("warning {check}{fix}")),
            "{found:?}"
        );

        m.herd_file("h", &lead("unix_sockets = \"all\""));
        let found = problems(&m, &herdr());
        assert!(
            found.contains(&format!("warning {check}{fix}")),
            "{found:?}"
        );
    }

    /// Lead `lead-h` of herd `h`, recorded as launched with every flag loopherd
    /// passes a lead, claiming the Claude `FakeProcs::pane` runs as pid 30.
    fn launched_lead(m: &Machine) -> (AgentRecord, Vec<String>) {
        let mut lead = member("lead-h", "h", "w1:p1", None);
        lead.role = Some(crate::ledger::Role::Lead);
        lead.claude_args = vec![
            "--settings".into(),
            crate::sandbox::settings_file(m.paths(), "lead-h")
                .display()
                .to_string(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            crate::sandbox::mcp_file(m.paths(), "lead-h")
                .display()
                .to_string(),
        ];
        lead.process = Some(crate::ledger::Process {
            pid: 30,
            start: 300,
        });
        let args = lead.claude_args.clone();
        (lead, args)
    }

    fn launch_problems(m: &Machine, herdr: &FakeHerdr) -> Vec<String> {
        problems(m, herdr)
            .into_iter()
            .filter(|p| p.contains(" lead lead-h launch:"))
            .collect()
    }

    #[test]
    fn a_live_lead_running_without_its_launch_flags_fails_naming_revive() {
        let mut m = machine(&ALL);
        let (lead, _) = launched_lead(&m);
        m.ledger(&[lead]);
        m.procs.set_cmdline(30, &["claude", "--resume", "abc"]);

        assert_eq!(
            launch_problems(&m, &herdr()),
            [format!(
                "failure lead lead-h launch: lead-h's Claude, pid 30, runs without --settings \
                 {}, --strict-mcp-config and --mcp-config {}, so its settings' denies don't \
                 hold and it reaches every MCP server you configure; fix: quit its Claude, then \
                 run loopherd revive --name lead-h",
                crate::sandbox::settings_file(m.paths(), "lead-h").display(),
                crate::sandbox::mcp_file(m.paths(), "lead-h").display(),
            )]
        );
    }

    #[test]
    fn a_revived_lead_its_hook_claimed_during_the_start_is_judged_by_its_command_line() {
        let mut m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file("h", &format!("repo = {repo:?}\n[lead]\nprompt = \"go\"\n"));
        let (mut lead, _) = launched_lead(&m);
        let worktree = crate::worktree::worktree_path(&repo, "lead-h");
        std::fs::create_dir_all(&worktree).unwrap();
        lead.repo = repo;
        lead.worktree = Some(worktree);
        lead.session_id = Some("abc".into());
        lead.workspace_label = Some("loopherd".into());
        lead.process = None;
        m.ledger(&[lead]);
        let kept = crate::sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        crate::sandbox::prepare(m.paths(), "lead-h", &kept, || Ok(Sockets::Blocked)).unwrap();
        let mut ledger = FileLedger::new(m.state().join("ledger.json"));
        let mut herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        herdr.on_start = Some(crate::process::claims_pane_claude(&ledger, "lead-h"));
        let reports = m.state().join("reports");
        let req = crate::revive::ReviveRequest {
            name: Some("lead-h".into()),
            dry_run: false,
            settle_timeout: Duration::from_secs(5),
            poll_interval: Duration::ZERO,
            start_timeout: Duration::from_secs(60),
            mailboxes: std::sync::Arc::new(FileMailboxes::at(&reports)),
            watch_locks: crate::watch::WatchLocks::in_dir(&reports),
            lock_timeout: Duration::from_secs(10),
            locks: std::sync::Arc::new(crate::authority::MemLocks::default()),
            startup: None,
            server: None,
            paths: m.paths().clone(),
            sandbox: |_| Ok(Sockets::Blocked),
            broker: |_, _| Ok(false),
            restart_broker: |_, _, _| Ok(()),
            brokers_only: false,
            same_workspace: false,
            terminate: |_| Ok(()),
            signalable: || Ok(()),
            backgrounded: |_, _| None,
            handoffs: std::sync::Arc::new(crate::handoff::FileHandoffs::new(&m.state())),
        };
        let revived =
            crate::revive::revive(&herdr, &m.procs, &mut ledger, &req, &|s| s.to_string()).unwrap();
        assert!(!revived.failed, "{revived:?}");

        let started = herdr.started();
        assert_eq!(started.len(), 1, "{revived:?}");
        set_lead_line(&mut m, &started[0].args);
        assert_eq!(launch_problems(&m, &herdr), Vec::<String>::new());

        m.procs.set_cmdline(30, &["claude", "--resume", "abc"]);
        let found = launch_problems(&m, &herdr);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "failure lead lead-h launch: lead-h's Claude, pid 30, runs without --settings "
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_live_lead_passed_another_settings_file_fails_and_one_with_its_own_flags_passes() {
        let mut m = machine(&ALL);
        let (lead, args) = launched_lead(&m);
        m.ledger(&[lead]);

        set_lead_line(&mut m, &args);
        assert_eq!(launch_problems(&m, &herdr()), Vec::<String>::new());

        let mut other = args.clone();
        other[1] = "/elsewhere/lead-h.json".into();
        set_lead_line(&mut m, &other);
        let found = launch_problems(&m, &herdr());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(&format!(
                "failure lead lead-h launch: lead-h's Claude, pid 30, runs without --settings {}, \
                 so its settings' denies don't hold;",
                crate::sandbox::settings_file(m.paths(), "lead-h").display()
            )),
            "{found:?}"
        );
    }

    #[test]
    fn a_live_lead_whose_command_line_cant_be_read_warns_naming_why() {
        let m = machine(&ALL);
        let (lead, _) = launched_lead(&m);
        m.ledger(&[lead]);

        assert_eq!(
            launch_problems(&m, &herdr()),
            [
                "warning lead lead-h launch: lead-h's command line isn't checked: doctor can't \
              read its Claude's, pid 30; fix: run loopherd doctor as the user its Claude runs \
              as"
            ]
        );
    }

    #[test]
    fn a_lead_herdr_lists_with_no_claimed_claude_warns_and_one_not_running_says_nothing() {
        let m = machine(&ALL);
        let (mut lead, _) = launched_lead(&m);
        lead.process = None;
        m.ledger(&[lead]);

        assert_eq!(launch_problems(&m, &herdr()), Vec::<String>::new());
        assert_eq!(
            launch_problems(&m, &herdr().with_agent("lead-h")),
            [
                "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
              running, but no Claude process is claimed for it; fix: quit its Claude, then run \
              loopherd revive --name lead-h, so its hook claims the new one"
            ]
        );
    }

    /// `m`'s [`launched_lead`] claiming a Claude that isn't seen, pid 77, listed by a
    /// herdr whose pane for it has shell `shell` and `foreground`.
    fn unseen_lead(m: &Machine, shell: u32, foreground: &[u32]) -> (AgentRecord, FakeHerdr) {
        let (mut lead, _) = launched_lead(m);
        let herdr = herdr();
        lead.pane_id = herdr.add_tab("w1", "lead-h", m.dir.path(), false);
        lead.process = Some(crate::ledger::Process {
            pid: 77,
            start: 700,
        });
        m.ledger(std::slice::from_ref(&lead));
        herdr.set_shell_pid(&lead.pane_id, Some(shell));
        herdr.set_foreground_pids(&lead.pane_id, foreground);
        let herdr = herdr.with_live_agent(Some("lead-h"), None, &lead.pane_id);
        (lead, herdr)
    }

    #[test]
    fn a_lead_herdr_lists_in_a_pane_that_runs_no_claude_gets_no_launch_check() {
        let m = machine(&ALL);
        let (lead, herdr) = unseen_lead(&m, 20, &[20]);
        assert_eq!(launch_problems(&m, &herdr), Vec::<String>::new());

        // After a herdr restart the agent is listed before its pane has a runtime.
        herdr.resume_pending(&lead.pane_id, None, 0);
        assert_eq!(launch_problems(&m, &herdr), Vec::<String>::new());

        let mut unclaimed = lead;
        unclaimed.process = None;
        m.ledger(&[unclaimed]);
        assert_eq!(launch_problems(&m, &herdr), Vec::<String>::new());
    }

    #[test]
    fn a_lead_whose_pane_runs_another_claude_than_the_one_claimed_warns_naming_revive() {
        let m = machine(&ALL);
        let (_, herdr) = unseen_lead(&m, 20, &[30]);

        assert_eq!(
            launch_problems(&m, &herdr),
            [
                "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
                 running, but its claimed Claude, pid 77, has ended and another runs in its pane; \
                 fix: quit its Claude, then run loopherd revive --name lead-h, so its hook claims \
                 the new one"
            ]
        );
    }

    #[test]
    fn a_lead_whose_pane_is_hidden_from_doctor_warns_naming_that_and_no_revive() {
        let m = machine(&ALL);
        // As inside a lead's sandbox, whose pid namespace shows no pane shell.
        let (mut lead, herdr) = unseen_lead(&m, 88, &[77]);
        let hidden = [
            "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
             running, but doctor can't see its Claude from here, as inside a lead's sandbox; fix: \
             run loopherd doctor from your own shell",
        ];
        assert_eq!(launch_problems(&m, &herdr), hidden);

        lead.process = None;
        m.ledger(&[lead]);
        assert_eq!(launch_problems(&m, &herdr), hidden);
    }

    #[test]
    fn a_lead_whose_pane_herdr_wont_read_warns_naming_that_and_no_revive() {
        let m = machine(&ALL);
        let (_, mut herdr) = unseen_lead(&m, 20, &[20]);
        herdr.hang_pane_pids = true;

        assert_eq!(
            launch_problems(&m, &herdr),
            [
                "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
                 running, but its claimed Claude, pid 77, isn't seen from here, and herdr didn't \
                 say what its pane runs; fix: run loopherd doctor again from your own shell"
            ]
        );
    }

    #[test]
    fn a_claimed_lead_whose_visible_pane_lists_no_process_warns_that_doctor_cant_tell() {
        let m = machine(&ALL);
        let (_, herdr) = unseen_lead(&m, 20, &[]);

        assert_eq!(
            launch_problems(&m, &herdr),
            [
                "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
                 running, but its claimed Claude, pid 77, isn't seen from here, and herdr didn't \
                 say what its pane runs; fix: run loopherd doctor again from your own shell"
            ]
        );
    }

    #[test]
    fn an_unclaimed_lead_warns_naming_revive_when_herdr_wont_read_its_pane_too() {
        let m = machine(&ALL);
        let (mut lead, mut herdr) = unseen_lead(&m, 20, &[]);
        lead.process = None;
        m.ledger(std::slice::from_ref(&lead));
        let unclaimed = [
            "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
             running, but no Claude process is claimed for it; fix: quit its Claude, then run \
             loopherd revive --name lead-h, so its hook claims the new one",
        ];
        assert_eq!(launch_problems(&m, &herdr), unclaimed, "nothing listed");

        herdr.hang_pane_pids = true;
        assert_eq!(launch_problems(&m, &herdr), unclaimed, "timed out");
        herdr.hang_pane_pids = false;

        herdr.fail_shell_pid = true;
        assert_eq!(launch_problems(&m, &herdr), unclaimed, "failed");
        herdr.fail_shell_pid = false;

        herdr.set_shell_pid(&lead.pane_id, None);
        assert_eq!(launch_problems(&m, &herdr), unclaimed, "no shell named");
    }

    #[test]
    fn a_lead_with_no_live_claude_warns_it_may_run_while_herdr_cant_be_listed() {
        let mut m = machine(&ALL);
        let (mut lead, args) = launched_lead(&m);
        let mut down = herdr();
        down.unreachable = true;
        let unknown = [
            "warning lead lead-h launch: lead-h's command line isn't checked: doctor can't tell \
             whether it runs, since herdr's agents can't be listed and no live Claude is claimed \
             for it; fix: once herdr answers, run loopherd doctor from your own shell",
        ];

        for process in [
            None,
            Some(crate::ledger::Process {
                pid: 77,
                start: 700,
            }),
        ] {
            lead.process = process;
            m.ledger(std::slice::from_ref(&lead));
            assert_eq!(launch_problems(&m, &down), unknown, "{process:?}");
        }

        // A live claimed Claude is judged without herdr.
        lead.process = Some(PANE_CLAUDE);
        m.ledger(std::slice::from_ref(&lead));
        set_lead_line(&mut m, &args);
        assert_eq!(launch_problems(&m, &down), Vec::<String>::new());
    }

    #[test]
    fn a_wedged_herdr_leaves_only_its_own_leads_in_doubt() {
        let m = machine(&ALL);
        let (mut lead, _) = launched_lead(&m);
        lead.process = None;
        let mut wedged = herdr();
        wedged.server = Some(crate::herdr::Server::NoAnswer {
            socket: Some("/run/here.sock".into()),
        });

        for (socket, warned) in [("/run/here.sock", 1), ("/run/other.sock", 0)] {
            lead.socket = Some(socket.into());
            m.ledger(std::slice::from_ref(&lead));
            let found = launch_problems(&m, &wedged);
            assert_eq!(found.len(), warned, "{socket}: {found:?}");
        }
    }

    #[test]
    fn a_lead_whose_claimed_pid_runs_another_process_isnt_judged_by_its_command_line() {
        let mut m = machine(&ALL);
        let (mut lead, _) = launched_lead(&m);
        lead.process = Some(crate::ledger::Process {
            pid: 30,
            start: 999,
        });
        m.ledger(&[lead]);
        m.procs.set_cmdline(30, &["claude", "--resume", "abc"]);

        assert_eq!(launch_problems(&m, &herdr()), Vec::<String>::new());
        let found = launch_problems(&m, &herdr().with_agent("lead-h"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "warning lead lead-h launch: lead-h's command line isn't checked: herdr lists it \
                 running, but its claimed Claude, pid 30, isn't seen from here"
            ),
            "{found:?}"
        );
    }

    /// Sets the command line of lead-h's Claude, pid 30, to `claude` with `args`.
    fn set_lead_line(m: &mut Machine, args: &[String]) {
        let args = args.iter().map(String::as_str);
        let line: Vec<&str> = std::iter::once("claude").chain(args).collect();
        m.procs.set_cmdline(30, &line);
    }

    #[test]
    fn a_live_lead_missing_one_mcp_flag_fails_naming_what_that_flag_loses() {
        let mut m = machine(&ALL);
        let (lead, args) = launched_lead(&m);
        m.ledger(&[lead]);
        let mcp = args[4].clone();
        let mut other_file = args.clone();
        other_file[4] = "/elsewhere/lead-h.mcp.json".into();
        let not_strict = [&args[..2], &args[3..]].concat();
        let fails = |lacks: String, lost: &str| {
            format!(
                "failure lead lead-h launch: lead-h's Claude, pid 30, runs without {lacks}, so \
                 {lost}; fix: quit its Claude, then run loopherd revive --name lead-h"
            )
        };
        let not_loaded = fails(
            format!("--mcp-config {mcp}"),
            "its herd's MCP servers aren't loaded",
        );
        let every_server = fails(
            "--strict-mcp-config".into(),
            "it reaches every MCP server you configure",
        );

        for (line, expected) in [
            (&other_file[..], &not_loaded),
            (&args[..3], &not_loaded),
            (&not_strict[..], &every_server),
        ] {
            set_lead_line(&mut m, line);
            assert_eq!(
                launch_problems(&m, &herdr()),
                std::slice::from_ref(expected),
                "{line:?}"
            );
        }
    }

    #[test]
    fn a_lead_an_older_loopherd_launched_isnt_told_its_launch_passed_the_mcp_flags() {
        let mut m = machine(&ALL);
        let (mut lead, args) = launched_lead(&m);
        lead.claude_args.truncate(2);
        m.ledger(&[lead]);
        set_lead_line(&mut m, &args[..2]);

        assert_eq!(
            launch_problems(&m, &herdr()),
            [format!(
                "failure lead lead-h launch: lead-h's Claude, pid 30, runs without \
                 --strict-mcp-config and --mcp-config {}, so it reaches every MCP server you \
                 configure; fix: quit its Claude, then run loopherd revive --name lead-h",
                args[4]
            )]
        );
    }

    #[test]
    fn on_native_windows_a_lead_relaunched_as_a_bare_resume_fails_naming_revive() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"");
        let (mut lead, _) = launched_lead(&m);
        lead.unsandboxed = Some(crate::sandbox::no_windows_sandbox().why);
        m.ledger(&[lead]);
        m.procs
            .add(30, r"C:\Users\u\.local\bin\claude.exe", 20, 300);
        m.procs.set_cmdline(
            30,
            &[r"C:\Users\u\.local\bin\claude.exe", "--resume", "abc"],
        );

        let found = launch_problems(&m, &herdr());

        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "failure lead lead-h launch: lead-h's Claude, pid 30, runs without --settings "
            ) && found[0].ends_with("fix: quit its Claude, then run loopherd revive --name lead-h"),
            "{found:?}"
        );
    }

    #[test]
    fn a_running_lead_whose_sandbox_cant_block_unix_sockets_is_named() {
        let m = machine(&ALL);
        let mut lead = member("lead-h", "h", "w1:p2", None);
        lead.role = Some(crate::ledger::Role::Lead);
        lead.claude_args = vec![
            "--settings".into(),
            crate::sandbox::settings_file(m.paths(), "lead-h")
                .display()
                .to_string(),
        ];
        lead.sockets_unblocked = Some("Claude Code finds no seccomp filter".into());
        m.ledger(&[lead]);
        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning lead "))
            .collect();
        assert_eq!(
            found,
            [
                "warning lead lead-h: lead-h's sandbox can't block Unix sockets (Claude Code finds \
              no seccomp filter), so herdr, your ssh agent and WSL2's Windows interop stay open \
              to it; fix: fix the sandbox check's cause, then quit its Claude and run loopherd \
              revive --name lead-h"
            ]
        );
    }

    #[test]
    fn a_sandbox_that_cant_start_only_warns_while_no_herd_has_a_lead() {
        let mut m = machine(&ALL);
        without_bubblewrap(&mut m);
        let repo = m.herd("h");
        m.herd_file("h", &format!("repo = {:?}\n", repo.to_str().unwrap()));
        assert_eq!(
            problems(&m, &herdr()),
            ["warning sandbox: can't start: bubblewrap not installed; \
                 no herd has a lead to run in it yet; fix: install bubblewrap"]
        );
    }

    #[test]
    fn a_repo_whose_sandbox_cant_start_is_judged_by_its_own_herds_leads() {
        let mut m = machine(&ALL);
        let led = m.herd("led");
        m.herd_file(
            "led",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n",
                led.to_str().unwrap()
            ),
        );
        let leadless = m.herd("leadless");
        m.install.sandboxes = probe_sandboxes(&m.setup, None, |_| Err(no_bubblewrap()));

        assert_eq!(
            problems(&m, &herdr()),
            [
                format!(
                    "warning sandbox {}: can't start: bubblewrap not installed; no herd on this \
                     repo has a lead to run in it yet; fix: install bubblewrap",
                    leadless.display()
                ),
                format!(
                    "failure sandbox {}: can't start: bubblewrap not installed; fix: install \
                     bubblewrap",
                    led.display()
                ),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_and_a_symlink_to_it_are_probed_once() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        let link = m.dir.path().join("link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        m.herd_file("linked", &format!("repo = {:?}\n", link.to_str().unwrap()));

        let probes = probe_sandboxes(&m.setup, None, |_| Ok(Sockets::Blocked));

        assert_eq!(probes, everywhere(Ok(Sockets::Blocked)));
    }

    /// `a-link` sorts first, so the check carries the leadless herd's path.
    #[cfg(unix)]
    #[test]
    fn a_check_named_by_a_symlink_still_counts_the_lead_on_the_checkout_itself() {
        let mut m = machine(&ALL);
        let led = m.herd("led");
        m.herd_file(
            "led",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n",
                led.to_str().unwrap()
            ),
        );
        let link = m.dir.path().join("a-link");
        std::os::unix::fs::symlink(&led, &link).unwrap();
        m.herd_file("linked", &format!("repo = {:?}\n", link.to_str().unwrap()));
        let other = m.herd("other");
        m.install.sandboxes = probe_sandboxes(&m.setup, None, |_| Err(no_bubblewrap()));

        assert_eq!(
            problems(&m, &herdr()),
            [
                format!(
                    "failure sandbox {}: can't start: bubblewrap not installed; fix: install \
                     bubblewrap",
                    link.display()
                ),
                format!(
                    "warning sandbox {}: can't start: bubblewrap not installed; no herd on this \
                     repo has a lead to run in it yet; fix: install bubblewrap",
                    other.display()
                ),
            ]
        );
    }

    #[test]
    fn a_missing_repo_isnt_probed_while_another_herds_repo_is_there() {
        let m = machine(&ALL);
        m.herd("there");
        m.herd_file("gone", "repo = \"/no/such/repo\"\n");
        let in_repo: crate::sandbox::Probe = |dir| {
            assert!(dir.ends_with("there"), "probed from {}", dir.display());
            Ok(Sockets::Blocked)
        };

        let probes = probe_sandboxes(&m.setup, None, in_repo);

        assert_eq!(probes, everywhere(Ok(Sockets::Blocked)));
    }

    #[test]
    fn a_running_lead_without_its_sandbox_is_named_with_how_to_resume_it_in_one() {
        let m = machine(&ALL);
        let mut old = member("lead-old", "h", "w1:p1", None);
        old.role = Some(crate::ledger::Role::Lead);
        let mut hook_only = member("lead-pre", "h", "w1:p2", None);
        hook_only.role = Some(crate::ledger::Role::Lead);
        hook_only.unsandboxed = Some("bubblewrap not installed".into());
        let settings = crate::sandbox::settings_file(m.paths(), "lead-ok");
        let mut sandboxed = member("lead-ok", "h", "w1:p3", None);
        sandboxed.role = Some(crate::ledger::Role::Lead);
        sandboxed.claude_args = vec!["--settings".into(), settings.display().to_string()];
        m.ledger(&[old, hook_only, sandboxed]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning lead "))
            .collect();

        assert_eq!(
            found,
            [
                "warning lead lead-old: lead-old runs without its sandbox (it was started \
                 without its sandbox), guarded by its tool hook alone; fix: quit its Claude and \
                 run loopherd revive --name lead-old",
                "warning lead lead-pre: lead-pre runs without its sandbox (bubblewrap not \
                 installed), guarded by its tool hook alone; fix: quit its Claude and run \
                 loopherd revive --name lead-pre",
            ]
        );
    }

    #[test]
    fn a_lead_in_a_linked_worktree_warns_naming_its_move_to_a_clone_and_one_in_a_clone_does_not() {
        let m = machine(&ALL);
        let linked = m.dir.path().join("worktrees/lead-old");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: /r/.git/worktrees/lead-old\n").unwrap();
        let cloned = m.dir.path().join("worktrees/lead-new");
        std::fs::create_dir_all(cloned.join(".git")).unwrap();
        let retired_dir = m.dir.path().join("worktrees/lead-gone");
        std::fs::create_dir_all(&retired_dir).unwrap();
        std::fs::write(
            retired_dir.join(".git"),
            "gitdir: /r/.git/worktrees/lead-gone\n",
        )
        .unwrap();
        let lead = |name: &str, herd: &str, tree: &Path, retired: bool| {
            let mut lead = member(name, herd, "w1:p1", None);
            lead.role = Some(crate::ledger::Role::Lead);
            lead.worktree = Some(tree.to_path_buf());
            lead.retired = retired;
            lead
        };
        m.ledger(&[
            lead("lead-old", "old", &linked, false),
            lead("lead-new", "new", &cloned, false),
            lead("lead-gone", "gone", &retired_dir, true),
        ]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("linked worktree"))
            .collect();

        assert_eq!(
            found,
            [format!(
                "warning lead lead-old: lead-old works in {}, a linked worktree of its herd's \
                 main checkout, so its sandbox's read-only .git/config.lock is the main \
                 checkout's and blocks every git config write there while it runs: git push -u \
                 sets no upstream, git branch -d leaves its config, git config and git remote \
                 add fail; deleting the lock lasts only until its next sandboxed command; fix: \
                 once it has handed off and finished, run loopherd retire --force --close \
                 lead-old, then loopherd lead old, which starts it in its own clone; if the retire \
                 keeps the worktree, save any untracked files, changes or commits in it you want \
                 to keep and run git -C '/r' worktree remove --force '{}' before loopherd lead",
                linked.display(),
                linked.display()
            )]
        );
    }

    #[test]
    fn a_lead_whose_launch_record_keeps_no_path_warns_naming_its_revive() {
        let m = machine(&ALL);
        let sandbox = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let mut leads = vec![];
        for (name, record) in [
            ("lead-old", r#"{"herd": "h", "args": []}"#),
            ("lead-empty", r#"{"herd": "h", "args": [], "path": ""}"#),
            (
                "lead-new",
                r#"{"herd": "h", "args": [], "path": "/usr/bin:/bin"}"#,
            ),
        ] {
            std::fs::write(sandbox.join(format!("{name}.lead.json")), record).unwrap();
            let mut lead = member(name, "h", "w1:p1", None);
            lead.role = Some(crate::ledger::Role::Lead);
            leads.push(lead);
        }
        m.ledger(&leads);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("keeps no PATH"))
            .collect();

        assert_eq!(
            found,
            [
                "warning lead lead-empty: lead-empty's launch record keeps no PATH, so its watch \
              and broker run gh, git and its herd's checks from whatever PATH they inherit; a \
              launch records none when its PATH is unset or holds only dirs a lead could \
              write; fix: quit its Claude and run loopherd revive --name lead-empty from a \
              shell whose PATH holds a dir outside the temp dir, world-writable dirs, the \
              lead's worktree and the state dir",
                "warning lead lead-old: lead-old's launch record keeps no PATH, so its watch and \
              broker run gh, git and its herd's checks from whatever PATH they inherit; a \
              launch records none when its PATH is unset or holds only dirs a lead could \
              write; fix: quit its Claude and run loopherd revive --name lead-old from a shell \
              whose PATH holds a dir outside the temp dir, world-writable dirs, the lead's \
              worktree and the state dir"
            ]
        );
    }

    #[test]
    fn a_broker_on_another_build_than_paths_warns_naming_the_shepherds_restart() {
        let mut m = machine(&ALL);
        let on_path = m.dir.path().join("bin/loopherd");
        let running = m.dir.path().join("target/release/loopherd");
        for exe in [&on_path, &running] {
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(exe, "loopherd").unwrap();
        }
        m.install.on_path = Some(on_path.clone());
        m.install.running = running;
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            ),
        );
        let kept = crate::sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        let mut leads = vec![];
        for name in ["lead-new", "lead-rebuilt", "lead-other", "lead-old"] {
            crate::sandbox::prepare(m.paths(), name, &kept, || {
                Ok(crate::sandbox::Sockets::Blocked)
            })
            .unwrap();
            let mut lead = member(name, "h", "w1:p1", None);
            lead.role = Some(crate::ledger::Role::Lead);
            let settings = crate::sandbox::settings_file(m.paths(), name);
            lead.claude_args = vec!["--settings".into(), settings.display().to_string()];
            leads.push(lead);
        }
        m.ledger(&leads);
        let mut held = vec![];
        let mut lock = |name: &str, record: String| {
            let lock = m
                .paths()
                .config_dir()
                .join("broker")
                .join(format!("{name}.lock"));
            std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock)
                .unwrap();
            held.push(crate::lock::Lock::try_take(file).unwrap().unwrap());
            std::fs::write(&lock, format!("300\nmarks\n{record}")).unwrap();
        };
        let version = env!("LOOPHERD_VERSION");
        let meta = std::fs::metadata(&on_path).unwrap();
        let (dev, ino) = (meta.dev(), meta.ino());
        let linked_bin = m.dir.path().join("linked-bin");
        std::os::unix::fs::symlink(on_path.parent().unwrap(), &linked_bin).unwrap();
        let linked = linked_bin.join("loopherd");
        lock(
            "lead-new",
            format!(
                "version {version}\nbinary {}\nfile {dev} {ino}\n",
                on_path.display()
            ),
        );
        lock(
            "lead-rebuilt",
            format!(
                "version {version}\nbinary {}\nfile {dev} {}\n",
                linked.display(),
                ino + 1
            ),
        );
        let on_path = on_path.canonicalize().unwrap();
        let on_path = on_path.display();
        lock(
            "lead-other",
            "version 0.0.1 (abc1234)\nbinary /old/loopherd\nfile 1 2\n".into(),
        );
        lock("lead-old", format!("version {version}\nbinary {on_path}\n"));

        let brokers: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| is_broker_check(p))
            .collect();

        let fix = |lead: &str| format!("fix: the shepherd runs loopherd broker-restart {lead}");
        assert_eq!(
            brokers,
            [
                format!(
                    "warning broker lead-old: lead-old's broker runs a loopherd from before \
                     brokers recorded their build, not the loopherd on PATH ({on_path}), so its \
                     lead's commands may fail; {}",
                    fix("lead-old")
                ),
                format!(
                    "warning broker lead-other: lead-other's broker runs loopherd 0.0.1 \
                     (abc1234) at /old/loopherd, not the loopherd on PATH ({on_path}), so its \
                     lead's commands may fail; {}",
                    fix("lead-other")
                ),
                format!(
                    "warning broker lead-rebuilt: lead-rebuilt's broker runs an earlier build of \
                     {on_path} (loopherd {version}), so its lead's commands may fail; {}",
                    fix("lead-rebuilt")
                ),
            ]
        );
    }

    /// lead-h of herd h, with a broker lock held and recording a rebuild of
    /// the loopherd on PATH, returned with the lock's path and its record
    /// once it runs that loopherd.
    fn lead_on_an_earlier_build(m: &mut Machine) -> (crate::lock::Lock, PathBuf, String) {
        leads_on_an_earlier_build(m, &["h"]).remove(0)
    }

    /// As [`lead_on_an_earlier_build`], for lead-<herd> of each of `herds`.
    fn leads_on_an_earlier_build(
        m: &mut Machine,
        herds: &[&str],
    ) -> Vec<(crate::lock::Lock, PathBuf, String)> {
        let on_path = m.dir.path().join("bin/loopherd");
        std::fs::create_dir_all(on_path.parent().unwrap()).unwrap();
        std::fs::write(&on_path, "loopherd").unwrap();
        m.install.on_path = Some(on_path.clone());
        let meta = std::fs::metadata(&on_path).unwrap();
        let record = |ino: u64| {
            format!(
                "300\nmarks\nversion {}\nbinary {}\nfile {} {ino}\n",
                env!("LOOPHERD_VERSION"),
                on_path.display(),
                meta.dev()
            )
        };
        let mut leads = vec![];
        let mut brokers = vec![];
        for (i, herd) in herds.iter().enumerate() {
            let name = format!("lead-{herd}");
            let repo = m.herd(herd);
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                    repo.to_str().unwrap()
                ),
            );
            let kept = crate::sandbox::Lead {
                herd: herd.to_string(),
                args: vec![],
                path: None,
            };
            crate::sandbox::prepare(m.paths(), &name, &kept, || {
                Ok(crate::sandbox::Sockets::Blocked)
            })
            .unwrap();
            let mut lead = member(&name, herd, &format!("w1:p{}", i + 1), None);
            lead.role = Some(crate::ledger::Role::Lead);
            let settings = crate::sandbox::settings_file(m.paths(), &name);
            lead.claude_args = vec!["--settings".into(), settings.display().to_string()];
            leads.push(lead);
            let lock = m.paths().config_dir().join(format!("broker/{name}.lock"));
            std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
            let held = crate::lock::Lock::try_take(std::fs::File::create(&lock).unwrap())
                .unwrap()
                .unwrap();
            std::fs::write(&lock, record(meta.ino() + 1)).unwrap();
            brokers.push((held, lock, record(meta.ino())));
        }
        m.ledger(&leads);
        brokers
    }

    /// Matched on the check's name, as a temp dir's path may itself say "broker".
    fn is_broker_check(problem: &str) -> bool {
        problem
            .split(':')
            .next()
            .is_some_and(|name| name.contains(" broker "))
    }

    fn broker_problems(m: &Machine) -> Vec<String> {
        problems(m, &herdr())
            .into_iter()
            .filter(|p| is_broker_check(p))
            .collect()
    }

    #[test]
    fn a_broker_that_moves_onto_the_install_within_the_grace_draws_no_warning() {
        let mut m = machine(&ALL);
        let (_held, lock, moved) = lead_on_an_earlier_build(&mut m);
        m.install.broker_move_grace = Duration::from_secs(30);
        let moving = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            std::fs::write(&lock, moved).unwrap();
        });

        let brokers = broker_problems(&m);

        moving.join().unwrap();
        assert_eq!(brokers, Vec::<String>::new());
    }

    #[test]
    fn a_broker_read_mid_rewrite_of_its_record_draws_no_warning_once_it_moves() {
        let mut m = machine(&ALL);
        let (_held, lock, moved) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, "").unwrap();
        m.install.broker_move_grace = Duration::from_secs(30);
        let moving = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            std::fs::write(&lock, moved).unwrap();
        });

        let brokers = broker_problems(&m);

        moving.join().unwrap();
        assert_eq!(brokers, Vec::<String>::new());
    }

    #[test]
    fn a_broker_that_stays_on_an_earlier_build_past_the_grace_is_warned_about() {
        let mut m = machine(&ALL);
        let (_held, _, _) = lead_on_an_earlier_build(&mut m);
        m.install.broker_move_grace = Duration::from_millis(100);

        let brokers = broker_problems(&m);

        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(
            brokers[0].ends_with("fix: the shepherd runs loopherd broker-restart lead-h"),
            "{}",
            brokers[0]
        );
    }

    #[test]
    fn a_broker_owed_a_restart_that_failed_or_never_began_is_warned_about() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, current).unwrap();
        crate::broker::testing::owe_restart(m.paths(), "lead-h");

        let brokers = broker_problems(&m);

        assert_eq!(
            brokers,
            [
                "warning broker lead-h: a restart of lead-h's broker is owed, as one failed or \
                 never began, so it may serve an older PATH or loopherd than its lead's; fix: \
                 the shepherd runs loopherd broker-restart lead-h"
            ]
        );
    }

    #[test]
    fn a_broker_owed_a_restart_whose_leads_record_is_unreadable_is_fixed_by_a_revive() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, current).unwrap();
        crate::broker::testing::owe_restart(m.paths(), "lead-h");
        std::fs::write(crate::sandbox::lead_file(m.paths(), "lead-h"), "{\"herd\"").unwrap();

        let brokers = broker_problems(&m);

        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(
            brokers[0].ends_with(
                "fix: its launch record is missing or unreadable, so quit its Claude and run \
                 loopherd revive --name lead-h"
            ),
            "{}",
            brokers[0]
        );
    }

    #[test]
    fn a_request_its_broker_answered_long_ago_but_cant_remove_is_warned_about() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, current).unwrap();
        let requests = crate::broker::requests_dir(m.paths(), "lead-h");
        let replies = crate::broker::dir(m.paths()).join("lead-h/replies");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        for (id, answered_ago) in [("0-001", 20 * 60), ("0-002", 60)] {
            std::fs::write(requests.join(format!("{id}.json")), "{}").unwrap();
            let reply = std::fs::File::create(replies.join(format!("{id}.json"))).unwrap();
            reply
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(answered_ago))
                .unwrap();
        }

        let brokers = broker_problems(&m);

        assert_eq!(
            brokers,
            [format!(
                "warning broker lead-h: lead-h's broker answered 1 request over 10m ago but \
                 can't remove it, so it keeps the reply and tries again each round: {}; fix: \
                 close what holds it open, such as a virus scanner, or delete it by hand, as \
                 it is answered already",
                requests.join("0-001.json").display()
            )]
        );
    }

    #[test]
    fn a_request_started_past_its_leads_wait_and_never_answered_is_warned_about() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, current).unwrap();
        let requests = crate::broker::requests_dir(m.paths(), "lead-h");
        let replies = crate::broker::dir(m.paths()).join("lead-h/replies");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let tell = r#"{"op":{"tell":{"name":"lh-1","text":"hi"}}}"#;
        let gate = r#"{"op":{"gate":{"rev":"abc1234"}}}"#;
        let (minutes, hours) = (60, 60 * 60);
        for (id, request, started_ago) in [
            ("0-001", tell, 20 * minutes),
            ("0-002", tell, 5 * minutes),
            // A gate still running looks the same until its lead would have given up on it.
            ("0-003", gate, 20 * minutes),
            ("0-004", gate, 7 * hours),
            ("0-005", "unreadable", 20 * minutes),
            ("0-006", tell, 7 * hours),
        ] {
            std::fs::write(requests.join(format!("{id}.json")), request).unwrap();
            let mark = std::fs::File::create(replies.join(format!("{id}.started"))).unwrap();
            mark.set_modified(std::time::SystemTime::now() - Duration::from_secs(started_ago))
                .unwrap();
        }
        // Answered just now, so its removal may yet succeed.
        std::fs::write(replies.join("0-006.json"), "{}").unwrap();

        let brokers = broker_problems(&m);

        assert_eq!(
            brokers,
            [format!(
                "warning broker lead-h: lead-h's broker started 2 requests longer ago than a lead \
                 waits for an answer, and has neither answered nor removed them: {}, {}; fix: \
                 check that the broker can write {}, and close what holds them open, such as a \
                 virus scanner, or delete them by hand; they never run again, but may have partly \
                 run",
                requests.join("0-001.json").display(),
                requests.join("0-004.json").display(),
                replies.display()
            )]
        );
    }

    #[test]
    fn a_broker_whose_restart_is_under_way_is_not_warned_about() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, current).unwrap();
        crate::broker::testing::owe_restart(m.paths(), "lead-h");
        let _restarting = crate::broker::testing::hold_restart(m.paths(), "lead-h");

        let brokers = broker_problems(&m);

        assert_eq!(brokers, Vec::<String>::new());
    }

    #[test]
    fn brokers_on_earlier_builds_share_one_grace() {
        let mut m = machine(&ALL);
        let _brokers = leads_on_an_earlier_build(&mut m, &["h", "i", "j"]);
        m.install.broker_move_grace = Duration::from_millis(600);

        let started = std::time::Instant::now();
        let brokers = broker_problems(&m);

        assert_eq!(brokers.len(), 3, "{brokers:?}");
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    /// Makes the broker behind `lock` record a loopherd at another path than PATH's.
    fn runs_another_build(lock: &Path) {
        std::fs::write(
            lock,
            "300\nmarks\nversion 0.0.1\nbinary /old/loopherd\nfile 1 1\n",
        )
        .unwrap();
    }

    #[test]
    fn a_broker_on_another_build_than_the_install_is_warned_about_without_a_wait() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        runs_another_build(&lock);
        m.install.broker_move_grace = Duration::from_secs(5);

        let started = std::time::Instant::now();
        let brokers = broker_problems(&m);

        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_broker_whose_record_names_no_build_is_warned_about_without_a_wait() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, "300\n").unwrap();
        m.install.broker_move_grace = Duration::from_secs(5);

        let started = std::time::Instant::now();
        let brokers = broker_problems(&m);

        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(
            brokers[0].contains("a loopherd from before brokers recorded their build"),
            "{}",
            brokers[0]
        );
    }

    #[test]
    fn a_broker_whose_record_stays_empty_past_the_grace_is_warned_about_without_a_cause() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, "").unwrap();
        m.install.broker_move_grace = Duration::from_millis(100);

        let brokers = broker_problems(&m);

        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(
            brokers[0].contains("a build its empty lock record doesn't name, maybe not")
                && !brokers[0].contains("starting or exiting")
                && !brokers[0].contains("before brokers recorded their build"),
            "{}",
            brokers[0]
        );
    }

    #[test]
    fn a_broker_whose_record_cant_be_read_is_warned_about_without_a_wait() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        std::fs::write(&lock, b"300\n\xff\xfe\n").unwrap();
        m.install.broker_move_grace = Duration::from_secs(30);

        let started = std::time::Instant::now();
        let brokers = broker_problems(&m);

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(
            brokers[0].contains("a build its unreadable lock record doesn't name")
                && !brokers[0].contains("before brokers recorded their build"),
            "{}",
            brokers[0]
        );
    }

    #[test]
    fn a_broker_whose_record_goes_after_the_running_check_is_unreadable_without_a_wait() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        m.install.broker_move_grace = Duration::from_secs(30);
        let own = BrokersOwn::of(&m.install);
        let read_lock = crate::broker::record_reader(m.paths(), "lead-h");
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            let _ = std::fs::remove_file(&lock);
            read_lock()
        };

        let check = broker_check_reading(&read, m.paths(), "lead-h", &own).unwrap();

        assert!(
            check
                .detail
                .contains("a build its unreadable lock record doesn't name"),
            "{}",
            check.detail
        );
        // One for the failed install and one for the build; a wait would read on.
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn a_broker_restarting_after_a_failed_move_isnt_called_one_from_before_builds() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        let own = BrokersOwn::of(&m.install);
        let install = std::fs::metadata(m.install.on_path.as_ref().unwrap()).unwrap();
        let failed = format!("{current}failed {} {}\n", install.dev(), install.ino());
        std::fs::write(&lock, &failed).unwrap();
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(match reads.get() {
                1 | 2 => failed.clone().into_bytes(),
                _ => vec![],
            })
        };

        let check = broker_check_reading(&read, m.paths(), "lead-h", &own).unwrap();

        assert!(
            check.detail.contains("lead-h's broker couldn't move onto")
                && check
                    .detail
                    .contains("serves on a build its empty lock record doesn't name")
                && !check.detail.contains("before brokers recorded their build"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn a_broker_record_read_torn_mid_character_is_read_again_until_it_names_a_build() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        runs_another_build(&lock);
        let own = BrokersOwn::of(&m.install);
        let read_lock = crate::broker::record_reader(m.paths(), "lead-h");
        // Ends its line, as where the rewrite meets the old record's newline, so
        // only its not being text keeps two agreeing reads from settling it.
        let torn = b"300\nmarks\nversion 0.0.1\nbinary /old/zo\xc3\n";
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            match reads.get() {
                1..=5 => Some(torn.to_vec()),
                _ => read_lock(),
            }
        };

        let recorded = recorded_after_moving(&read, &own);

        assert!(
            matches!(&recorded, crate::broker::Recorded::Binary(b) if b.path == Path::new("/old/loopherd")),
            "{recorded:?}"
        );
    }

    #[test]
    fn a_broker_writing_its_first_record_is_never_read_as_naming_no_build() {
        let mut m = machine(&ALL);
        let (_held, lock, current) = lead_on_an_earlier_build(&mut m);
        m.install.broker_move_grace = Duration::from_secs(2);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let starting = std::thread::spawn({
            let stop = stop.clone();
            move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::fs::write(&lock, "").unwrap();
                    std::thread::sleep(Duration::from_micros(300));
                    std::fs::write(&lock, &current).unwrap();
                    std::thread::sleep(Duration::from_micros(300));
                }
            }
        });

        let unrecorded = (0..2000)
            .filter(|_| {
                let own = BrokersOwn::of(&m.install);
                let read = crate::broker::record_reader(m.paths(), "lead-h");
                recorded_after_moving(&read, &own) == crate::broker::Recorded::NoBuild
            })
            .count();

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        starting.join().unwrap();
        assert_eq!(unrecorded, 0);
    }

    #[test]
    fn doctor_run_inside_a_broker_on_another_build_doesnt_say_it_moves() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        runs_another_build(&lock);
        m.install.in_broker_of = Some("lead-h".into());

        let brokers = broker_problems(&m);

        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(brokers[0].contains("/old/loopherd"), "{}", brokers[0]);
    }

    #[test]
    fn a_broker_whose_check_of_the_install_failed_is_warned_about_without_a_wait_or_a_move() {
        let mut m = machine(&ALL);
        let (_held, lock, _) = lead_on_an_earlier_build(&mut m);
        let install = std::fs::metadata(m.install.on_path.as_ref().unwrap()).unwrap();
        let record = std::fs::read_to_string(&lock).unwrap();
        let failed = format!("{record}failed {} {}\n", install.dev(), install.ino());
        std::fs::write(&lock, failed).unwrap();
        m.install.broker_move_grace = Duration::from_secs(5);
        m.install.in_broker_of = Some("lead-h".into());

        let started = std::time::Instant::now();
        let brokers = broker_problems(&m);

        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(brokers.len(), 1, "{brokers:?}");
        assert!(
            brokers[0].contains("lead-h's broker couldn't move onto the loopherd on PATH")
                && brokers[0].contains("serves on an earlier build")
                && !brokers[0].contains("moves onto"),
            "{}",
            brokers[0]
        );
    }

    #[test]
    fn doctor_run_inside_a_leads_broker_says_that_broker_moves_once_answered() {
        let mut m = machine(&ALL);
        let (_held, _, _) = lead_on_an_earlier_build(&mut m);
        m.install.in_broker_of = Some("lead-h".into());

        let out = text(&m.checks(None, &herdr()).unwrap(), true);

        assert!(broker_problems(&m).is_empty());
        assert!(
            out.contains("lead-h's broker runs this check, and moves onto the loopherd on PATH"),
            "{out}"
        );
    }

    #[test]
    fn with_no_loopherd_on_path_a_broker_is_checked_against_the_running_binary() {
        let mut m = machine(&ALL);
        let running = m.dir.path().join("target/release/loopherd");
        std::fs::create_dir_all(running.parent().unwrap()).unwrap();
        std::fs::write(&running, "loopherd").unwrap();
        m.install.on_path = None;
        m.install.running = running.clone();
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            ),
        );
        let kept = crate::sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        crate::sandbox::prepare(m.paths(), "lead-h", &kept, || {
            Ok(crate::sandbox::Sockets::Blocked)
        })
        .unwrap();
        let mut lead = member("lead-h", "h", "w1:p1", None);
        lead.role = Some(crate::ledger::Role::Lead);
        let settings = crate::sandbox::settings_file(m.paths(), "lead-h");
        lead.claude_args = vec!["--settings".into(), settings.display().to_string()];
        m.ledger(&[lead]);
        let lock = m.paths().config_dir().join("broker/lead-h.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&lock).unwrap();
        let _held = crate::lock::Lock::try_take(file).unwrap().unwrap();
        std::fs::write(
            &lock,
            "300\nmarks\nversion 0.0.1 (abc1234)\nbinary /old/loopherd\nfile 1 2\n",
        )
        .unwrap();

        let brokers: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| is_broker_check(p))
            .collect();

        assert_eq!(
            brokers,
            [format!(
                "warning broker lead-h: lead-h's broker runs loopherd 0.0.1 (abc1234) at \
                 /old/loopherd, not this one ({}), so its lead's commands may fail; \
                 fix: the shepherd runs loopherd broker-restart lead-h",
                running.canonicalize().unwrap().display()
            )]
        );
    }

    #[test]
    fn an_unretired_lead_on_this_herdr_with_no_broker_fails_naming_revive() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            ),
        );
        let kept = crate::sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        crate::sandbox::prepare(m.paths(), "lead-up", &kept, || {
            Ok(crate::sandbox::Sockets::Blocked)
        })
        .unwrap();
        let settings = crate::sandbox::settings_file(m.paths(), "lead-up");
        let lead = |name: &str| {
            let mut lead = member(name, "h", "w1:p1", None);
            lead.role = Some(crate::ledger::Role::Lead);
            lead.claude_args = vec!["--settings".into(), settings.display().to_string()];
            lead
        };
        let mut retired = lead("lead-old");
        retired.retired = true;
        let mut elsewhere = lead("lead-dev");
        elsewhere.socket = Some("/run/dev.sock".into());
        m.ledger(&[lead("lead-down"), lead("lead-up"), retired, elsewhere]);
        let paths = m.paths().clone();
        let ledger = FileLedger::new(m.state().join("ledger.json"));
        let serving = std::thread::spawn(move || {
            let herdr = herdr();
            let host = crate::broker::Host {
                shepherd: &crate::authority::MemShepherd::default(),
                handoffs: &crate::authority::NoHandoffs,
                paused: &crate::authority::MemPaused::default(),
                locks: &crate::authority::MemLocks::default(),
                gates: &crate::authority::MemGates::default(),
                herdr: &herdr,
                procs: &crate::process::ProcFs,
                claude_dir: None,
                process: crate::ledger::Process { pid: 0, start: 0 },
                live: |session| session.to_string(),
                backgrounded: |_, _| None,
                spawn_waiter: |_, _| Ok(()),
                prs: &crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None)),
                lfs: &crate::lfs_lock::GitLfs,
                follow: None,
                leash: None,
                start_errors: false,
                path: None,
                elsewhere: None,
                reserve: None,
                gh: None,
            };
            let poll = Duration::from_millis(10);
            crate::broker::serve(
                &host,
                &crate::authority::MemAuthority::new(ledger.clone()),
                &paths,
                "lead-up",
                poll,
                None,
            )
        });
        let given_up = std::time::Instant::now() + Duration::from_secs(5);
        while !crate::broker::running(m.paths(), "lead-up") {
            assert!(!serving.is_finished(), "{:?}", serving.join());
            assert!(
                std::time::Instant::now() < given_up,
                "the broker never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let brokers = |socket: Option<&str>| -> Vec<String> {
            let mut herdr = herdr();
            herdr.socket = socket.map(PathBuf::from);
            problems(&m, &herdr)
                .into_iter()
                .filter(|p| p.starts_with("failure broker"))
                .collect()
        };
        let down = |name: &str| {
            format!(
                "failure broker {name}: no broker is running for {name}, so its \
                 loopherd commands fail; fix: loopherd revive --name {name}"
            )
        };

        assert_eq!(brokers(Some("/run/live.sock")), [down("lead-down")]);
        assert_eq!(brokers(None), [down("lead-dev"), down("lead-down")]);
        let mut ledger = FileLedger::new(m.state().join("ledger.json"));
        ledger
            .update("lead-up", &mut |r| {
                r.retired = true;
                Ok(())
            })
            .unwrap();
        serving.join().unwrap().unwrap();
    }

    /// The accounts whose tokens expire, and gh's active login.
    struct Expiring(&'static [Option<&'static str>], Option<&'static str>);

    impl ExpiringTokens for Expiring {
        fn expires(&self, account: Option<&str>) -> bool {
            self.0.contains(&account)
        }

        fn active(&self) -> Option<String> {
            self.1.map(str::to_string)
        }
    }

    #[test]
    fn a_lead_with_no_broker_whose_gh_token_expires_is_warned() {
        let m = machine(&ALL);
        let herds = [
            ("h", "", "gh_account = \"acme\"\n"),
            ("plain", "", ""),
            ("lasting", "", "gh_account = \"bob\"\n"),
            ("own", "merge_guard = \"credentials\"\n", ""),
            ("up", "", ""),
        ];
        let mut leads = vec![];
        for (herd, lead, top) in herds {
            let repo = m.herd(herd);
            let repo = repo.to_str().unwrap();
            m.herd_file(
                herd,
                &format!("{top}repo = {repo:?}\n[lead]\nprompt = \"go\"\n{lead}"),
            );
            let mut lead = member(&format!("lead-{herd}"), herd, "w1:p1", None);
            lead.role = Some(crate::ledger::Role::Lead);
            leads.push(lead);
        }
        let mut retired = leads[0].clone();
        retired.name = "lead-old".into();
        retired.retired = true;
        leads.push(retired);
        m.ledger(&leads);
        let _serving = crate::broker::stand_in(m.paths(), "lead-up");
        let setup = m.setup.as_ref().unwrap();
        let warned = |only: Option<&str>, tokens: Expiring| -> Vec<String> {
            expiring_token_checks(setup, only, None, &m.procs, &tokens)
                .iter()
                .map(|c| format!("{}: {}; {}", c.name, c.detail, c.fix.as_deref().unwrap()))
                .collect()
        };
        let warning = |lead: &str, whose: &str| {
            format!(
                "gh token {lead}: the gh token {lead} uses, {whose}'s, expires, and no broker is \
                 running to renew it, so its gh and git fetch fail with HTTP 401 once it has; \
                 loopherd revive --name {lead}, or gh auth login --no-expiring for a token that \
                 doesn't expire"
            )
        };

        let same = || Expiring(&[Some("acme"), None], Some("acme"));
        assert_eq!(
            warned(Some("h"), same()),
            [warning("lead-h", "acme")],
            "gh's active account is the herd's"
        );
        assert_eq!(
            warned(None, Expiring(&[Some("acme"), None], None)),
            [
                warning("lead-h", "acme"),
                warning("lead-plain", "gh's active account")
            ]
        );
        // The herd's own token lasts, and gh's active one doesn't.
        assert_eq!(
            warned(Some("lasting"), same()),
            [warning("lead-lasting", "acme")]
        );
        assert_eq!(
            warned(
                Some("h"),
                Expiring(&[Some("acme"), Some("other")], Some("other"))
            ),
            [warning("lead-h", "acme"), warning("lead-h", "other")]
        );
        assert!(warned(Some("own"), same()).is_empty());
    }

    /// A worker of `herd` its ledger entry shows started with its sandbox.
    fn sandboxed_worker(m: &Machine, name: &str, herd: &str) -> AgentRecord {
        let settings = crate::sandbox::settings_file(m.paths(), name);
        AgentRecord {
            claude_args: vec!["--settings".into(), settings.display().to_string()],
            ..member(name, herd, "w1:p1", None)
        }
    }

    fn lead_of(herd: &str) -> AgentRecord {
        AgentRecord {
            role: Some(crate::ledger::Role::Lead),
            ..member(&format!("lead-{herd}"), herd, "w1:p2", None)
        }
    }

    const LEAD: &str = "[lead]\nprompt = \"go\"\n";

    /// The gh token warnings of a machine whose herd `h`, of account acme, has
    /// `tables` in its file and `members` in the ledger, where `tokens` expire.
    fn worker_token_warnings(
        m: &Machine,
        tables: &str,
        members: &[AgentRecord],
        tokens: Expiring,
    ) -> Vec<String> {
        let repo = m.herd("h");
        let text = format!("gh_account = \"acme\"\nrepo = {repo:?}\n{tables}");
        m.herd_file("h", &text);
        m.ledger(members);
        expiring_token_checks(m.setup.as_ref().unwrap(), None, None, &m.procs, &tokens)
            .iter()
            .map(|c| format!("{}: {}; {}", c.name, c.detail, c.fix.as_deref().unwrap()))
            .collect()
    }

    fn acmes() -> Expiring {
        Expiring(&[Some("acme")], Some("other"))
    }

    fn unled_warning(whose: &str, lead_fix: &str) -> String {
        format!(
            "herd h gh token: the gh token its sandboxed workers use, {whose}'s, expires, and no \
             lead's broker runs here to renew it, so their gh and git fetch fail with HTTP 401 \
             once it has; gh auth login --no-expiring for a token that doesn't expire, or \
             {lead_fix}, whose broker renews it"
        )
    }

    #[test]
    fn a_herd_with_sandboxed_workers_and_no_lead_here_is_warned_once_of_its_expiring_gh_token() {
        let retired = AgentRecord {
            retired: true,
            ..lead_of("h")
        };
        let away = AgentRecord {
            host: Some("desk".into()),
            ..lead_of("h")
        };
        let run = "loopherd lead h";
        let add = "add a [lead] to its herd file and run loopherd lead h";
        for (case, tables, lead, fix) in [
            ("no [lead]", "", None, add),
            ("lead never started", LEAD, None, run),
            ("retired lead", LEAD, Some(retired), run),
            ("lead on another host", LEAD, Some(away), run),
        ] {
            let m = machine(&ALL);
            let workers = ["w-1", "w-2"].map(|name| sandboxed_worker(&m, name, "h"));
            let members: Vec<_> = workers.into_iter().chain(lead).collect();

            let warned = worker_token_warnings(&m, tables, &members, acmes());

            assert_eq!(warned, [unled_warning("acme", fix)], "{case}");
        }
    }

    #[test]
    fn only_the_gh_token_of_an_unled_herds_own_account_is_asked_about() {
        let m = machine(&ALL);
        let worker = [sandboxed_worker(&m, "w-1", "h")];
        let warned = |tokens| worker_token_warnings(&m, LEAD, &worker, tokens);

        assert!(warned(Expiring(&[], Some("other"))).is_empty(), "it lasts");
        assert!(
            warned(Expiring(&[Some("other"), None], Some("other"))).is_empty(),
            "only gh's active account's expires"
        );
        // gh finds a token only by the login as it spells it.
        assert_eq!(
            warned(Expiring(&[Some("Acme")], Some("Acme"))),
            [unled_warning("Acme", "loopherd lead h")]
        );
    }

    #[test]
    fn a_herd_none_of_whose_workers_here_needs_a_broker_to_renew_its_gh_token_isnt_warned() {
        let credentials = format!("{LEAD}merge_guard = \"credentials\"\n");
        let sandboxed = |m: &Machine| sandboxed_worker(m, "w-1", "h");
        type Worker<'a> = &'a dyn Fn(&Machine) -> AgentRecord;
        let cases: [(&str, &str, Worker); 5] = [
            ("credentials guard", &credentials, &sandboxed),
            ("unsandboxed", LEAD, &|_| member("w-1", "h", "w1:p1", None)),
            ("on another host", LEAD, &|m| AgentRecord {
                host: Some("desk".into()),
                ..sandboxed(m)
            }),
            ("retired", LEAD, &|m| AgentRecord {
                retired: true,
                ..sandboxed(m)
            }),
            ("resumed without its settings", LEAD, &|m| AgentRecord {
                process: Some(PANE_CLAUDE),
                ..sandboxed(m)
            }),
        ];
        for (case, tables, worker) in cases {
            let mut m = machine(&ALL);
            set_lead_line(&mut m, &["--resume".into(), "abc".into()]);
            let worker = worker(&m);

            let warned = worker_token_warnings(&m, tables, &[worker], acmes());

            assert_eq!(warned, Vec::<String>::new(), "{case}");
        }
    }

    #[test]
    fn an_open_lead_speaks_for_its_sandboxed_workers_gh_token() {
        let m = machine(&ALL);
        let members = [sandboxed_worker(&m, "w-1", "h"), lead_of("h")];
        let warned = || worker_token_warnings(&m, LEAD, &members, acmes());

        let down = warned();
        assert_eq!(down.len(), 1, "{down:?}");
        assert!(down[0].starts_with("gh token lead-h: "), "{down:?}");

        let _serving = crate::broker::stand_in(m.paths(), "lead-h");
        assert_eq!(warned(), Vec::<String>::new(), "its broker renews it");
    }

    #[test]
    fn an_expiring_gh_token_is_warned_of_except_on_native_windows() {
        let mut m = machine(&ALL);
        for herd in ["h", "unled"] {
            let repo = m.herd(herd);
            m.herd_file(herd, &format!("repo = {repo:?}\n{LEAD}"));
        }
        m.ledger(&[lead_of("h"), sandboxed_worker(&m, "w-1", "unled")]);

        for (native_windows, warned) in [(false, true), (true, false)] {
            m.install.native_windows = native_windows;
            let tokens = Expiring(&[None], None);
            let (procs, logins) = (&m.procs, &m.logins);
            let checks = checks(&m.install, &m.setup, None, &herdr(), procs, logins, &tokens);

            let checks = checks.unwrap();
            for name in ["gh token lead-h", "herd unled gh token"] {
                let found = checks.iter().any(|c| c.name == name);
                assert_eq!(found, warned, "{name}, native Windows: {native_windows}");
            }
        }
    }

    #[test]
    fn a_herd_whose_workers_run_on_prefer_is_named_and_one_on_off_or_require_isnt() {
        let m = machine(&ALL);
        for (herd, worker) in [("off", "off"), ("pre", "prefer"), ("req", "require")] {
            let repo = m.herd(herd);
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
                     [worker]\nsandbox = \"{worker}\"\n",
                    repo.to_str().unwrap()
                ),
            );
        }

        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd pre workers: sandbox prefer: its workers start unsandboxed \
                 whenever their sandbox can't start; fix: loopherd herd set pre worker.sandbox \
                 '\"require\"'"
            ]
        );
    }

    #[test]
    fn a_herd_whose_workers_worktrees_are_in_claudes_temp_dir_fails_under_require_and_warns_under_prefer()
     {
        let mut m = machine(&ALL);
        m.setup.as_mut().unwrap().paths.env =
            |name| (name == "CLAUDE_CODE_TMPDIR").then(|| "/fake-tmp".into());
        // SAFETY: getuid can't fail and touches no memory.
        let root = format!("/fake-tmp/claude-{}", unsafe { libc::getuid() });
        for (herd, worker, repo) in [
            ("req", "require", format!("{root}/req")),
            ("pre", "prefer", format!("{root}/pre")),
            ("off", "off", format!("{root}/off")),
            ("home", "require", "/home/me/home".to_string()),
        ] {
            m.herd_file(
                herd,
                &format!(
                    "repo = {repo:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
                     [worker]\nsandbox = \"{worker}\"\n"
                ),
            );
        }

        let exposed: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("worker sandbox repo"))
            .collect();

        let why = |herd: &str| {
            format!(
                "its workers' worktrees in {root}/{herd}-worktrees are inside {root}, which \
                 Claude Code's sandbox opens to writes, so each can write the others and the \
                 main checkout"
            )
        };
        assert_eq!(
            exposed,
            [
                format!(
                    "warning herd pre worker sandbox repo: {}; fix: move its repo out of it",
                    why("pre")
                ),
                format!(
                    "failure herd req worker sandbox repo: {}; fix: move its repo out of it, or \
                     loopherd herd set req worker.sandbox '\"prefer\"' to start its workers \
                     with it as a warning",
                    why("req")
                ),
            ]
        );
    }

    #[test]
    fn a_machine_hosting_on_an_authority_with_its_token_in_client_json_is_told_how_to_replace_it() {
        let m = machine(&ALL);
        let config = m.paths().config_dir().to_path_buf();
        std::fs::create_dir_all(config.join("authority")).unwrap();
        let hosts = "host = \"desk\"\n[authority]\nurl = \"https://cloud:7443\"\n";
        std::fs::write(config.join("config.toml"), hosts).unwrap();
        let client = r#"{"url": "https://cloud:7443", "device": "desk", "token": "t"}"#;
        std::fs::write(config.join("authority/client.json"), client).unwrap();

        let check = readable_token_check(m.paths()).unwrap();

        assert_eq!(
            check.fix.unwrap(),
            "replace it: quit each sandboxed member's Claude and run loopherd revive --name \
             <name>, so its sandbox hides the new one, then on the authority run loopherd \
             authority devices to see whose desk is, loopherd authority revoke desk and loopherd \
             authority pair --person <that person>, here run the join command that prints with \
             --device desk, and restart loopherd host"
        );
        let split = r#"{"url": "https://cloud:7443", "device": "desk"}"#;
        std::fs::write(config.join("authority/client.json"), split).unwrap();
        assert!(readable_token_check(m.paths()).is_none());
    }

    #[test]
    fn a_worker_whose_sandbox_predates_the_tokens_own_file_is_flagged_on_a_paired_machine_alone() {
        let m = machine(&ALL);
        let config = m.paths().config_dir().to_path_buf();
        let worker = member("w-old", "h", "p1", None);
        let file = crate::worker_sandbox::settings_file(m.paths(), "w-old");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let sandboxed = |deny_read: &[PathBuf]| {
            let settings = json!({"sandbox": {"filesystem": {"denyRead": deny_read}}});
            std::fs::write(&file, settings.to_string()).unwrap();
            worker_reads_token_check(m.paths(), &worker)
        };
        let locks = m.paths().locks_dir();
        assert!(sandboxed(std::slice::from_ref(&locks)).is_none());

        std::fs::write(m.config(), "authority = \"https://desk:7443\"\n").unwrap();

        let check = sandboxed(std::slice::from_ref(&locks)).unwrap();
        assert_eq!(check.name, "worker w-old");
        assert_eq!(
            check.fix.unwrap(),
            "quit its Claude and run loopherd revive --name w-old"
        );
        let hidden = config.join("authority/private");
        assert!(sandboxed(&[locks, hidden]).is_none());
    }

    #[test]
    fn a_credentials_herd_whose_workers_sandbox_isnt_required_fails() {
        let m = machine(&ALL);
        for (herd, lines) in [
            ("off", "[worker]\nsandbox = \"off\"\n"),
            ("unset", ""),
            ("pre", "[worker]\nsandbox = \"prefer\"\n"),
            ("req", "[worker]\nsandbox = \"require\"\n"),
        ] {
            let repo = m.herd(herd);
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
                     [lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n{lines}",
                    repo.to_str().unwrap()
                ),
            );
        }

        let checks = m.checks(None, &herdr()).unwrap();

        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| c.status == Status::Failure && c.detail.contains("[worker] sandbox is"))
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(failed, ["herd off", "herd pre", "herd unset"]);
        assert!(!checks.iter().any(|c| c.name.ends_with(" workers")));
    }

    #[test]
    fn a_credentials_herds_worker_args_under_require_name_the_switches_feed_names() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\nargs = [\"--add-dir\", \"/a\"]\n[template.t]\nparams = []\n\
                 prompt = \"go\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 [worker]\nsandbox = \"require\"\n",
                repo.to_str().unwrap()
            ),
        );

        let problems = problems(&m, &herdr());

        let allowed = crate::sandbox::ALLOWED_ARGS;
        assert_eq!(
            problems
                .iter()
                .filter(|p| p.contains("worker args"))
                .cloned()
                .collect::<Vec<_>>(),
            [format!(
                "failure herd h worker args: --add-dir /a, from herd h's args; fix: drop it (a \
                 sandboxed worker takes only {allowed}), or loopherd herd set h \
                 lead.merge_guard '\"hook\"' and loopherd herd set h worker.sandbox \
                 '\"prefer\"' to start its workers with it as a warning"
            )]
        );
    }

    #[test]
    fn a_credentials_herd_under_prefer_fails_as_invalid_and_reports_no_worker_warnings() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\nargs = [\"--add-dir\", \"/a\"]\n[template.t]\nparams = []\n\
                 prompt = \"go\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 [worker]\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            ),
        );

        let checks = m.checks(None, &herdr()).unwrap();

        let herd = checks.iter().find(|c| c.name == "herd h").unwrap();
        assert_eq!(herd.status, Status::Failure, "{}", herd.detail);
        assert!(
            !checks
                .iter()
                .any(|c| c.status == Status::Warning && c.name.starts_with("herd h ")),
            "{checks:?}"
        );
    }

    #[test]
    fn a_running_worker_without_its_herds_sandbox_is_named_and_one_in_an_off_herd_isnt() {
        let m = machine(&ALL);
        for (herd, worker) in [("h", "require"), ("plain", "off")] {
            let repo = m.herd(herd);
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
                     [worker]\nsandbox = \"{worker}\"\n",
                    repo.to_str().unwrap()
                ),
            );
        }
        let old = member("w-old", "h", "w1:p1", None);
        let mut flagged = member("w-pre", "h", "w1:p2", None);
        flagged.unsandboxed = Some("bubblewrap not installed".into());
        let settings = crate::sandbox::settings_file(m.paths(), "w-ok");
        let mut sandboxed = member("w-ok", "h", "w1:p3", None);
        sandboxed.claude_args = vec!["--settings".into(), settings.display().to_string()];
        let off = member("w-off", "plain", "w1:p4", None);
        m.ledger(&[old, flagged, sandboxed, off]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning worker "))
            .collect();

        assert_eq!(
            found,
            [
                "warning worker w-old: w-old runs unsandboxed (it was started without its \
                 sandbox); fix: quit its Claude and run loopherd revive --name w-old",
                "warning worker w-pre: w-pre runs unsandboxed (bubblewrap not installed); fix: \
                 quit its Claude and run loopherd revive --name w-pre",
            ]
        );
    }

    #[test]
    fn a_live_worker_resumed_without_its_settings_is_named_with_the_revive_that_fixes_it() {
        let mut m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
                 [worker]\nsandbox = \"require\"\n",
                repo.to_str().unwrap()
            ),
        );
        let settings = crate::sandbox::settings_file(m.paths(), "w-1");
        let mut worker = member("w-1", "h", "w1:p1", None);
        worker.claude_args = vec!["--settings".into(), settings.display().to_string()];
        worker.process = Some(PANE_CLAUDE);
        let launched = worker.claude_args.clone();
        m.ledger(&[worker]);
        let found = |m: &Machine| -> Vec<String> {
            problems(m, &herdr())
                .into_iter()
                .filter(|p| p.starts_with("warning worker "))
                .collect()
        };

        assert_eq!(found(&m), Vec::<String>::new(), "unread");
        set_lead_line(&mut m, &launched);
        assert_eq!(found(&m), Vec::<String>::new(), "with its settings");
        set_lead_line(&mut m, &["--resume".into(), "abc".into()]);
        assert_eq!(
            found(&m),
            [
                "warning worker w-1: w-1 runs unsandboxed (its Claude runs without the \
                 --settings it was started with); fix: quit its Claude and run loopherd revive \
                 --name w-1"
            ]
        );
    }

    #[test]
    fn a_running_sandboxed_worker_whose_herd_is_gone_is_named() {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("w-gone.member.json"),
            r#"{"herd": "gone", "template": "t", "args": []}"#,
        )
        .unwrap();
        m.ledger(&[member("w-gone", "gone", "w1:p1", None)]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning worker "))
            .collect();

        assert_eq!(
            found,
            [
                "warning worker w-gone: its sandbox isn't checked: w-gone was started in herd \
                 gone's worker sandbox, and herd gone is gone; restore its herd file, or run \
                 loopherd retire w-gone; fix: fix that, then run loopherd doctor again"
            ]
        );
    }

    /// A herdr on [`FAKE_SOCKET`] in each state that answers nothing, and what
    /// a fix that needs it has the human do first.
    fn unanswering_herdrs() -> [(&'static str, FakeHerdr, &'static str); 4] {
        let with = |server: Option<Server>, fail_server| {
            let mut herdr = herdr();
            herdr.server = server;
            herdr.fail_server = fail_server;
            herdr.set_unreachable(true);
            herdr
        };
        let socket = || Some(PathBuf::from(FAKE_SOCKET));
        let restart = "restart herdr's server";
        [
            (
                "not running",
                with(Some(Server::NotRunning { socket: socket() }), false),
                "start herdr",
            ),
            (
                "no answer",
                with(Some(Server::NoAnswer { socket: socket() }), false),
                restart,
            ),
            (
                "missing",
                with(Some(Server::Missing), false),
                "install the herdr CLI and start herdr",
            ),
            ("failed", with(None, true), restart),
        ]
    }

    /// The `sandbox lead-*` warnings doctor gives with `member.json` kept
    /// under `name`, `lead.json` too when `lead`, and `record` in the ledger.
    fn member_file_warnings(name: &str, lead: bool, record: Option<AgentRecord>) -> Vec<String> {
        member_file_warnings_from(name, lead, record, &herdr())
    }

    fn member_file_warnings_from(
        name: &str,
        lead: bool,
        record: Option<AgentRecord>,
        herdr: &FakeHerdr,
    ) -> Vec<String> {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        if lead {
            std::fs::write(
                dir.join(format!("{name}.lead.json")),
                r#"{"herd":"x","args":[]}"#,
            )
            .unwrap();
        }
        let kept = dir.join(format!("{name}.member.json"));
        std::fs::write(&kept, r#"{"herd": "h", "template": "t", "args": []}"#).unwrap();
        m.ledger(&record.into_iter().collect::<Vec<_>>());
        problems(&m, herdr)
            .into_iter()
            .filter(|p| p.starts_with(&format!("warning sandbox {name}")))
            .map(|p| p.replace(&kept.display().to_string(), "<kept>"))
            .collect()
    }

    #[test]
    fn a_worker_record_kept_under_a_ledgered_lead_s_name_names_revive() {
        let mut lead = member("lead-x", "x", "w1:p1", None);
        lead.role = Some(crate::ledger::Role::Lead);

        assert_eq!(
            member_file_warnings("lead-x", true, Some(lead)),
            [
                "warning sandbox lead-x: <kept> keeps a worker under lead lead-x's name, so \
                 loopherd doesn't know lead lead-x by its settings; fix: delete it, then quit \
                 lead lead-x's Claude and run loopherd revive --name lead-x"
            ]
        );
    }

    #[test]
    fn a_worker_record_kept_under_a_lead_name_the_ledger_lacks_is_called_stale() {
        let stale = "warning sandbox lead-foo: <kept> keeps a worker under the lead name \
                     lead-foo, and the ledger holds no member lead-foo, so it is stale; fix: \
                     once no worker named lead-foo runs, delete it and the lead-foo.json and \
                     lead-foo.mcp.json beside it";

        for lead in [false, true] {
            assert_eq!(member_file_warnings("lead-foo", lead, None), [stale]);
        }
    }

    #[test]
    fn a_worker_s_kept_record_under_a_lead_name_names_retire_retired_or_not() {
        let retire = "warning sandbox lead-q: <kept> is worker lead-q's kept record, under a \
                      lead's name; fix: quit its Claude if it still runs, then run loopherd \
                      retire --close lead-q; its member, settings and MCP files go once its tab \
                      is closed";

        for (lead, retired) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut worker = member("lead-q", "h", "w1:p1", None);
            worker.retired = retired;
            assert_eq!(member_file_warnings("lead-q", lead, Some(worker)), [retire]);
        }
    }

    #[test]
    fn a_worker_s_kept_record_under_a_lead_name_names_starting_herdr_first_while_it_is_down() {
        let herdr = herdr();
        herdr.set_unreachable(true);
        let mut lead = member("lead-x", "x", "w1:p1", Some(FAKE_SOCKET));
        lead.role = Some(crate::ledger::Role::Lead);
        lead.retired = true;

        assert_eq!(
            member_file_warnings_from(
                "lead-q",
                false,
                Some(member("lead-q", "h", "w1:p1", Some(FAKE_SOCKET))),
                &herdr
            ),
            [
                "warning sandbox lead-q: <kept> is worker lead-q's kept record, under a lead's \
                 name; fix: start herdr, then run loopherd retire --close lead-q; its member, \
                 settings and MCP files go once its tab is closed"
            ]
        );
        assert_eq!(
            member_file_warnings_from("lead-x", true, Some(lead), &herdr),
            [
                "warning sandbox lead-x: <kept> keeps a worker under retired lead lead-x's \
                 name; fix: start herdr, then run loopherd retire --close lead-x; its member, \
                 settings and MCP files go once its tab is closed"
            ]
        );
    }

    #[test]
    fn a_worker_s_kept_record_on_a_herdr_that_did_not_answer_names_that_herdr_s_own_fix_first() {
        for (state, herdr, first) in unanswering_herdrs() {
            let worker = member("lead-q", "h", "w1:p1", Some(FAKE_SOCKET));
            assert_eq!(
                member_file_warnings_from("lead-q", false, Some(worker), &herdr),
                [format!(
                    "warning sandbox lead-q: <kept> is worker lead-q's kept record, under a \
                     lead's name; fix: {first}, then run loopherd retire --close lead-q; its \
                     member, settings and MCP files go once its tab is closed"
                )],
                "{state}"
            );
        }
    }

    #[test]
    fn a_worker_s_kept_record_on_another_herdr_names_retiring_it_there_while_this_one_is_down() {
        for (state, herdr, _) in unanswering_herdrs() {
            let worker = member("lead-q", "h", "w1:p1", Some("/run/other.sock"));
            assert_eq!(
                member_file_warnings_from("lead-q", false, Some(worker), &herdr),
                [
                    "warning sandbox lead-q: <kept> is worker lead-q's kept record, under a \
                     lead's name; fix: quit its Claude if it still runs, then run loopherd \
                     retire --close lead-q in herdr session /run/other.sock, since only that \
                     herdr sees its tab close and lets retire remove its member, settings and \
                     MCP files"
                ],
                "{state}"
            );
        }
    }

    #[test]
    fn a_worker_record_kept_under_a_retired_lead_s_name_names_retire_not_revive() {
        let mut lead = member("lead-x", "x", "w1:p1", None);
        lead.role = Some(crate::ledger::Role::Lead);
        lead.retired = true;

        assert_eq!(
            member_file_warnings("lead-x", true, Some(lead)),
            [
                "warning sandbox lead-x: <kept> keeps a worker under retired lead lead-x's \
                 name; fix: run loopherd retire --close lead-x; its member, settings and MCP \
                 files go once its tab is closed"
            ]
        );
    }

    #[test]
    fn a_worker_record_kept_under_a_name_whose_role_is_unknown_says_so() {
        let mut record = member("lead-x", "x", "w1:p1", None);
        record.role = Some(crate::ledger::Role::Unknown("overseer".into()));

        assert_eq!(
            member_file_warnings("lead-x", true, Some(record)),
            [
                "warning sandbox lead-x: <kept> keeps a worker under the lead name lead-x, \
                 which the ledger records with a role this loopherd doesn't know, so it can't \
                 tell whether the file hides a lead's settings; fix: run loopherd doctor from \
                 the release that recorded lead-x"
            ]
        );
    }

    #[test]
    fn a_kept_record_of_a_member_on_another_herdr_names_retiring_it_there() {
        let mut worker = member("lead-q", "h", "w1:p1", Some("/run/other.sock"));
        worker.retired = true;
        let mut lead = member("lead-x", "x", "w1:p1", Some("/run/other.sock"));
        lead.role = Some(crate::ledger::Role::Lead);
        lead.retired = true;

        assert_eq!(
            member_file_warnings("lead-q", false, Some(worker)),
            [
                "warning sandbox lead-q: <kept> is worker lead-q's kept record, under a lead's \
                 name; fix: quit its Claude if it still runs, then run loopherd retire --close \
                 lead-q in herdr session /run/other.sock, since only that herdr sees its tab \
                 close and lets retire remove its member, settings and MCP files"
            ]
        );
        assert_eq!(
            member_file_warnings("lead-x", true, Some(lead)),
            [
                "warning sandbox lead-x: <kept> keeps a worker under retired lead lead-x's \
                 name; fix: run loopherd retire --close lead-x in herdr session \
                 /run/other.sock, since only that herdr sees its tab close and lets retire \
                 remove its member, settings and MCP files"
            ]
        );
    }

    #[test]
    fn an_unretired_worker_with_a_kept_lead_gets_no_revive_fix() {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lead-x.lead.json"), r#"{"herd":"x","args":[]}"#).unwrap();
        let kept = dir.join("lead-x.member.json");
        std::fs::write(&kept, r#"{"herd":"h","template":"t","args":[]}"#).unwrap();
        m.ledger(&[member("lead-x", "h", "w1:p1", None)]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("a lead's name"))
            .map(|p| p.replace(&kept.display().to_string(), "<kept>"))
            .collect();

        assert_eq!(
            found,
            [
                "warning worker lead-x: lead-x is a worker under a lead's name, which revive \
                 would resume as lead lead-x from the kept lead-x.lead.json; fix: quit its \
                 Claude, run loopherd retire --close lead-x, whose sandbox files go once its \
                 tab is closed, and start it again under another name",
                "warning sandbox lead-x: <kept> is worker lead-x's kept record, under a lead's \
                 name; fix: quit its Claude if it still runs, then run loopherd retire --close \
                 lead-x; its member, settings and MCP files go once its tab is closed",
            ]
        );
    }

    #[test]
    fn a_member_under_a_shepherds_name_is_warned_of_until_retired() {
        let m = machine(&ALL);
        m.herd("h");
        let mut retired = member("shepherd-old", "h", "w1:p3", None);
        retired.retired = true;
        m.ledger(&[
            member("shepherd-docs", "h", "w1:p2", None),
            member("shepherds-dog", "h", "w1:p4", None),
            retired,
        ]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("shepherd's name"))
            .collect();

        assert_eq!(
            found,
            [
                "warning member shepherd-docs: shepherd-docs is a member under a shepherd's \
                 name, so while it runs it counts as that live shepherd, and neither its lead \
                 nor loopherd tell can reach it; fix: quit its Claude, run loopherd retire \
                 --close shepherd-docs and start it again under another name",
            ]
        );
    }

    #[test]
    fn a_ledgered_worker_with_a_lead_name_and_a_kept_lead_is_named() {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["lead-w", "lead-x", "lead-y"] {
            std::fs::write(
                dir.join(format!("{name}.lead.json")),
                r#"{"herd":"x","args":[]}"#,
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("lead-x.member.json"),
            r#"{"herd":"h","template":"t","args":[]}"#,
        )
        .unwrap();
        m.herd("h");
        let mut lead = member("lead-h", "h", "w1:p1", None);
        lead.role = Some(crate::ledger::Role::Lead);
        let spawned = member("lead-w", "h", "w1:p4", None);
        let mut worker = member("lead-x", "h", "w1:p2", None);
        worker.template = Some("t".into());
        let mut retired = member("lead-y", "h", "w1:p3", None);
        retired.retired = true;
        m.ledger(&[lead, spawned, worker, retired]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning worker lead-"))
            .collect();

        assert_eq!(
            found,
            [
                "warning worker lead-w: lead-w is a worker under a lead's name, which revive \
                 would resume as lead lead-w from the kept lead-w.lead.json; fix: quit its \
                 Claude, run loopherd retire --close lead-w and start it again under another name",
                "warning worker lead-x: lead-x is a worker under a lead's name, which revive \
                 would resume as lead lead-x from the kept lead-x.lead.json; fix: quit its \
                 Claude, run loopherd retire --close lead-x, whose sandbox files go once its \
                 tab is closed, and start it again under another name",
            ]
        );
    }

    /// The `worker lead-*` warnings for a template worker `lead-x` with a
    /// member file and a bare spawn `lead-w`, each recorded on `socket`.
    fn lead_named_worker_warnings(socket: Option<&str>) -> Vec<String> {
        lead_named_worker_warnings_from(socket, &herdr())
    }

    fn lead_named_worker_warnings_from(socket: Option<&str>, herdr: &FakeHerdr) -> Vec<String> {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["lead-w", "lead-x"] {
            std::fs::write(
                dir.join(format!("{name}.lead.json")),
                r#"{"herd":"x","args":[]}"#,
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("lead-x.member.json"),
            r#"{"herd":"h","template":"t","args":[]}"#,
        )
        .unwrap();
        m.herd("h");
        let spawned = member("lead-w", "h", "w1:p4", socket);
        let mut worker = member("lead-x", "h", "w1:p2", socket);
        worker.template = Some("t".into());
        m.ledger(&[spawned, worker]);
        problems(&m, herdr)
            .into_iter()
            .filter(|p| p.starts_with("warning worker lead-"))
            .collect()
    }

    const PLAIN_RETIRE_WARNINGS: [&str; 2] = [
        "warning worker lead-w: lead-w is a worker under a lead's name, which revive would \
         resume as lead lead-w from the kept lead-w.lead.json; fix: quit its Claude, run \
         loopherd retire --close lead-w and start it again under another name",
        "warning worker lead-x: lead-x is a worker under a lead's name, which revive would \
         resume as lead lead-x from the kept lead-x.lead.json; fix: quit its Claude, run \
         loopherd retire --close lead-x, whose sandbox files go once its tab is closed, and \
         start it again under another name",
    ];

    #[test]
    fn a_socketless_lead_named_worker_names_a_plain_retire() {
        assert_eq!(lead_named_worker_warnings(None), PLAIN_RETIRE_WARNINGS);
    }

    #[test]
    fn a_lead_named_worker_on_another_spelling_of_this_herdrs_socket_names_a_plain_retire() {
        let run = tempfile::tempdir().unwrap();
        let socket = run.path().join("herdr.sock");
        std::fs::write(&socket, "").unwrap();
        let link = run.path().join("link");
        std::os::unix::fs::symlink(run.path(), &link).unwrap();
        let mut herdr = herdr();
        herdr.socket = Some(socket);
        let recorded = link.join("herdr.sock");

        assert_eq!(
            lead_named_worker_warnings_from(recorded.to_str(), &herdr),
            PLAIN_RETIRE_WARNINGS
        );
    }

    #[test]
    fn a_lead_named_worker_on_this_herdr_names_a_plain_retire() {
        assert_eq!(
            lead_named_worker_warnings(Some(FAKE_SOCKET)),
            [
                "warning worker lead-w: lead-w is a worker under a lead's name, which revive \
                 would resume as lead lead-w from the kept lead-w.lead.json; fix: quit its \
                 Claude, run loopherd retire --close lead-w and start it again under another name",
                "warning worker lead-x: lead-x is a worker under a lead's name, which revive \
                 would resume as lead lead-x from the kept lead-x.lead.json; fix: quit its \
                 Claude, run loopherd retire --close lead-x, whose sandbox files go once its \
                 tab is closed, and start it again under another name",
            ]
        );
    }

    #[test]
    fn a_lead_named_worker_on_another_herdr_names_retiring_it_there() {
        let there = [
            "warning worker lead-w: lead-w is a worker under a lead's name, which revive would \
             resume as lead lead-w from the kept lead-w.lead.json; fix: quit its Claude, run \
             loopherd retire --close lead-w in herdr session /run/other.sock and start it again \
             under another name",
            "warning worker lead-x: lead-x is a worker under a lead's name, which revive would \
             resume as lead lead-x from the kept lead-x.lead.json; fix: quit its Claude, run \
             loopherd retire --close lead-x in herdr session /run/other.sock, since only that \
             herdr sees its tab close and lets retire remove its sandbox files, and start it \
             again under another name",
        ];
        let other = Some("/run/other.sock");
        assert_eq!(lead_named_worker_warnings(other), there);
        // This herdr being down is no reason to start it.
        for (state, herdr, _) in unanswering_herdrs() {
            assert_eq!(
                lead_named_worker_warnings_from(other, &herdr),
                there,
                "{state}"
            );
        }
    }

    #[test]
    fn a_lead_named_worker_on_a_herdr_that_did_not_answer_names_that_herdrs_own_fix_first() {
        for (state, herdr, first) in unanswering_herdrs() {
            assert_eq!(
                lead_named_worker_warnings_from(Some(FAKE_SOCKET), &herdr),
                [
                    format!(
                        "warning worker lead-w: lead-w is a worker under a lead's name, which \
                         revive would resume as lead lead-w from the kept lead-w.lead.json; fix: \
                         {first}, then run loopherd retire --close lead-w and start it again \
                         under another name"
                    ),
                    format!(
                        "warning worker lead-x: lead-x is a worker under a lead's name, which \
                         revive would resume as lead lead-x from the kept lead-x.lead.json; fix: \
                         {first}, then run loopherd retire --close lead-x, whose sandbox files \
                         go once its tab is closed, and start it again under another name"
                    ),
                ],
                "{state}"
            );
        }
    }

    #[test]
    fn a_ledgered_worker_with_a_lead_name_and_an_unreadable_kept_lead_is_named_as_failing_revive() {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("lead-x.lead.json");
        std::fs::write(&kept, "not json").unwrap();
        m.ledger(&[member("lead-x", "h", "w1:p2", None)]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning worker lead-"))
            .collect();

        let [warning] = found.as_slice() else {
            panic!("{found:?}")
        };
        let prefix = format!(
            "warning worker lead-x: lead-x is a worker under a lead's name, and revive fails on \
             it, since the kept lead-x.lead.json under that name doesn't load: parse {}: ",
            kept.display()
        );
        assert!(warning.starts_with(&prefix), "{warning}");
        assert!(
            warning.ends_with(
                "; fix: quit its Claude, run loopherd retire --close lead-x and start it again \
                 under another name"
            ),
            "{warning}"
        );
    }

    /// The problems with the ledger role of a `lead-x` whose role is from
    /// another version, with `kept` as its `.lead.json`.
    fn unknown_role_warnings(kept: Option<&str>) -> Vec<String> {
        let m = machine(&ALL);
        let dir = m.paths().config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lead-x.lead.json");
        if let Some(kept) = kept {
            std::fs::write(&file, kept).unwrap();
        }
        let mut record = member("lead-x", "h", "w1:p2", None);
        record.role = Some(crate::ledger::Role::Unknown("overseer".into()));
        m.ledger(&[record]);

        problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("lead-x.lead.json") || p.contains("a role this loopherd"))
            .map(|p| p.replace(&file.display().to_string(), "<kept>"))
            .collect()
    }

    #[test]
    fn a_role_from_another_version_with_an_unreadable_kept_lead_is_named_as_failing_revive() {
        let found = unknown_role_warnings(Some("not json"));

        let [warning] = found.as_slice() else {
            panic!("{found:?}")
        };
        assert!(
            warning.starts_with(
                "warning member lead-x: the ledger records lead-x with a role this loopherd \
                 doesn't know, and revive fails on it, since its kept lead-x.lead.json doesn't \
                 load: parse <kept>: "
            ),
            "{warning}"
        );
        assert!(
            warning.ends_with(
                "; fix: quit its Claude, then run loopherd revive --name lead-x from the release \
                 that recorded it"
            ),
            "{warning}"
        );
    }

    #[test]
    fn a_role_from_another_version_whose_kept_lead_loads_or_is_missing_is_not_named() {
        let kept = r#"{"herd":"h","args":[]}"#;

        assert_eq!(unknown_role_warnings(Some(kept)), Vec::<String>::new());
        assert_eq!(unknown_role_warnings(None), Vec::<String>::new());
    }

    #[test]
    fn a_ledgered_worker_with_a_lead_name_and_no_kept_lead_is_not_named() {
        let m = machine(&ALL);
        let spawned = member("lead-x", "h", "w1:p2", None);
        let mut added = member("lead-z", "h", "w1:p3", None);
        added.template = Some("t".into());
        m.ledger(&[spawned, added]);

        let found: Vec<_> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("warning worker lead-"))
            .collect();

        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn a_herd_whose_lead_runs_on_prefer_is_named() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            ),
        );
        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd h sandbox: prefer: its lead starts without the sandbox, \
              guarded by its tool hook alone, whenever the sandbox can't start; \
              fix: loopherd herd set h lead.sandbox '\"require\"'"
            ]
        );
    }

    #[test]
    fn a_herd_whose_lead_may_use_every_unix_socket_is_warned_of_and_of_windows_interop() {
        let mut m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nunix_sockets = \"all\"\n",
                repo.to_str().unwrap()
            ),
        );
        let opened = "warning herd h unix_sockets: lead-h's sandbox lets it use any Unix socket, \
                      as herd h's [lead] unix_sockets = \"all\" says, which reopens the herdr \
                      socket, your ssh agent and WSL2's Windows interop to it";
        let fix = "; fix: loopherd herd unset h lead.unix_sockets";
        assert_eq!(problems(&m, &herdr()), [format!("{opened}{fix}")]);

        m.install.wsl_interop = true;
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "{opened}; WSL2's Windows interop is enabled on this machine, so it can run \
                 Windows programs outside its sandbox{fix}"
            )]
        );
    }

    #[test]
    fn on_macos_a_lead_whose_gh_the_sandbox_breaks_is_warned_of_with_the_key_that_allows_it() {
        let mut m = machine(&ALL);
        let repo = m.herd("h");
        let herd = |lead: &str| m.herd_file("h", &format!("repo = {repo:?}\n{lead}"));
        let lead = "[lead]\nprompt = \"go\"\nmerge = true\n";

        herd(lead);
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());

        m.install.macos = true;
        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd h gh: lead-h's sandbox blocks macOS's certificate service, so its \
                 gh calls fail with x509: OSStatus -26276 and it can't check, review or merge \
                 PRs; the fix opens that service to it, which could carry data out past its \
                 network checks; fix: loopherd herd set h lead.weaker_network_isolation true"
            ]
        );
    }

    #[test]
    fn a_herd_whose_lead_may_reach_the_certificate_service_is_warned_of_on_every_os() {
        let mut m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n\
                 weaker_network_isolation = true\n",
                repo.to_str().unwrap()
            ),
        );

        for macos in [false, true] {
            m.install.macos = macos;
            assert_eq!(
                problems(&m, &herdr()),
                [
                    "warning herd h weaker_network_isolation: lead-h's sandbox lets it reach \
                     macOS's certificate service, com.apple.trustd.agent, as herd h's [lead] \
                     weaker_network_isolation = true says, which could carry data out past its \
                     network checks; fix: loopherd herd unset h lead.weaker_network_isolation"
                ],
                "macos {macos}"
            );
        }
    }

    /// Writes the human's `~/.claude/settings.json`, returning its path.
    fn user_settings(m: &Machine, text: &str) -> PathBuf {
        let file = m.paths().home.join(".claude/settings.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
    }

    #[test]
    fn user_settings_that_loosen_a_leads_sandbox_fail_under_require_and_warn_under_prefer() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        let lead = |mode: &str| {
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nsandbox = \"{mode}\"\n",
                repo.to_str().unwrap()
            )
        };
        let file = user_settings(&m, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);
        let file = file.display();

        m.herd_file("h", &lead("require"));
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h sandbox settings: {file}: sandbox.excludedCommands runs \
                 \"docker *\" outside it; fix: remove it, or loopherd herd set h lead.sandbox \
                 '\"prefer\"' to start its lead with it as a warning"
            )]
        );

        m.herd_file("h", &lead("prefer"));
        let problems = problems(&m, &herdr());
        assert!(
            problems.contains(&format!(
                "warning herd h sandbox settings: {file}: sandbox.excludedCommands runs \
                 \"docker *\" outside it; fix: remove it"
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn a_claude_config_dirs_settings_that_loosen_a_leads_sandbox_fail() {
        let mut m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n",
                repo.to_str().unwrap()
            ),
        );
        let config_dir = m.dir.path().join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        let file = config_dir.join("settings.json");
        std::fs::write(&file, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#).unwrap();
        m.setup.as_mut().unwrap().paths.claude_config_dir = Some(config_dir);

        let problems = problems(&m, &herdr());

        assert!(
            problems.iter().any(|p| p.starts_with(&format!(
                "failure herd h sandbox settings: {}: sandbox.excludedCommands runs \"docker *\" \
                 outside it",
                file.display()
            ))),
            "{problems:?}"
        );
    }

    #[test]
    fn a_leads_repo_inside_claudes_temp_dir_fails_under_require_and_warns_under_prefer() {
        let mut m = machine(&ALL);
        let os_tmp = tempfile::tempdir().unwrap();
        m.setup.as_mut().unwrap().paths.env = temp_env(m.dir.path(), os_tmp.path());
        let root = m.dir.path().join(crate::test_fakes::claude_uid_dir());
        let repo = root.join("proj");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let lead = |mode: &str| {
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nsandbox = \"{mode}\"\n",
                repo.to_str().unwrap()
            )
        };
        let exposed = format!(
            "its worktree {} is inside {}, which Claude Code's sandbox opens to writes, so the \
             herd's other worktrees and main checkout there are writable",
            root.join("proj-worktrees/lead-h").display(),
            root.display()
        );

        m.herd_file("h", &lead("require"));
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h sandbox repo: {exposed}; fix: move its repo out of it, or \
                 loopherd herd set h lead.sandbox '\"prefer\"' to start its lead with it as a \
                 warning"
            )]
        );

        m.herd_file("h", &lead("prefer"));
        let found = problems(&m, &herdr());
        assert!(
            found.contains(&format!(
                "warning herd h sandbox repo: {exposed}; fix: move its repo out of it"
            )),
            "{found:?}"
        );

        // A running sandboxed lead is judged by the temp dir its settings pin,
        // and warned of a shell whose env gives another.
        let settings = m.dir.path().join("config/sandbox/lead-h.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            r#"{"env": {"CLAUDE_CODE_TMPDIR": "/srv/elsewhere"}}"#,
        )
        .unwrap();
        let mut lead_record = member("lead-h", "h", "w1:p1", None);
        lead_record.role = Some(crate::ledger::Role::Lead);
        lead_record.claude_args = vec!["--settings".into(), settings.display().to_string()];
        lead_record.process = Some(PANE_CLAUDE);
        m.ledger(std::slice::from_ref(&lead_record));
        let found = problems(&m, &herdr());
        assert!(
            !found.iter().any(|p| p.contains("sandbox repo")),
            "{found:?}"
        );
        let uid = crate::test_fakes::claude_uid_dir();
        assert!(
            found.contains(&format!(
                "warning herd h sandbox temp dir: lead-h's settings pin /srv/elsewhere/{uid} as \
                 its sandbox's open temp dir, but this env gives {}, which its next start would \
                 pin, and there {exposed}; fix: move its repo out of it, or run loopherd doctor \
                 from the shell that starts its lead",
                open_roots_shown(m.dir.path(), os_tmp.path())
            )),
            "{found:?}"
        );

        // A pin this env would make again, spelled as the dir itself, is no mismatch.
        std::fs::write(
            &settings,
            format!(
                r#"{{"env": {{"CLAUDE_CODE_TMPDIR": {:?}}}}}"#,
                root.display().to_string()
            ),
        )
        .unwrap();
        let found = problems(&m, &herdr());
        assert!(
            !found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );

        // Where only the pin is exposed, reviving pins this env's instead.
        m.setup.as_mut().unwrap().paths.env = temp_env(Path::new("/srv/next"), os_tmp.path());
        let found = problems(&m, &herdr());
        assert!(
            found.contains(&format!(
                "warning herd h sandbox temp dir: lead-h's settings pin {} as its sandbox's open \
                 temp dir, but this env gives /srv/next/{uid}, which its next start would pin; \
                 fix: run loopherd doctor from the shell that starts its lead, or quit its \
                 Claude and run loopherd revive --name lead-h to pin this env's",
                open_roots_shown(&root, os_tmp.path())
            )),
            "{found:?}"
        );
        assert!(
            found.contains(&format!(
                "warning herd h sandbox repo: {exposed}; fix: move its repo out of it"
            )),
            "{found:?}"
        );

        // A retired lead is judged by this env, as its next start would be.
        let mut retired = lead_record.clone();
        retired.retired = true;
        m.ledger(&[retired]);
        let found = problems(&m, &herdr());
        assert!(
            !found
                .iter()
                .any(|p| p.contains("sandbox repo") || p.contains("sandbox temp dir")),
            "{found:?}"
        );
        m.setup.as_mut().unwrap().paths.env = temp_env(m.dir.path(), os_tmp.path());
        std::fs::write(
            &settings,
            r#"{"env": {"CLAUDE_CODE_TMPDIR": "/srv/elsewhere"}}"#,
        )
        .unwrap();

        // A lead running without its sandbox ignores the pin its stale settings hold.
        let mut hook_only = lead_record.clone();
        hook_only.unsandboxed = Some("bubblewrap not installed".into());
        m.ledger(&[hook_only]);
        let found = problems(&m, &herdr());
        assert!(
            found.contains(&format!(
                "warning herd h sandbox repo: {exposed}; fix: move its repo out of it"
            )),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
        m.ledger(std::slice::from_ref(&lead_record));

        // A pinned base too long for its commands' temp dir opens the pinned OS one too.
        let long = "/srv/a-claude-code-temp-dir-too-long-for-commands";
        let os = m.dir.path().display().to_string();
        std::fs::write(
            &settings,
            format!(r#"{{"env": {{"CLAUDE_CODE_TMPDIR": {long:?}, "TMPDIR": {os:?}}}}}"#),
        )
        .unwrap();
        let found = problems(&m, &herdr());
        assert!(
            found.contains(&format!(
                "warning herd h sandbox repo: {exposed}; fix: move its repo out of it"
            )),
            "{found:?}"
        );
    }

    /// The Claude [`crate::process::FakeProcs::pane`] runs.
    const PANE_CLAUDE: crate::ledger::Process = crate::ledger::Process {
        pid: 30,
        start: 300,
    };

    /// A `prefer` herd `h` whose repo sits in the Claude temp dir `m`'s env
    /// gives, and lead-h's settings pinning `pin`; returns the lead's record,
    /// running sandboxed in [`PANE_CLAUDE`], and the repo's exposure line.
    fn pinned_lead(m: &mut Machine, pin: &Path) -> (AgentRecord, String) {
        m.setup.as_mut().unwrap().paths.env = crate::test_fakes::claude_tmpdir_env(m.dir.path());
        let root = m.dir.path().join(crate::test_fakes::claude_uid_dir());
        let repo = root.join("proj");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            ),
        );
        let settings = m.dir.path().join("config/sandbox/lead-h.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let pin = pin.display().to_string();
        std::fs::write(
            &settings,
            format!(r#"{{"env": {{"CLAUDE_CODE_TMPDIR": {pin:?}}}}}"#),
        )
        .unwrap();
        let mut lead = member("lead-h", "h", "w1:p1", None);
        lead.role = Some(crate::ledger::Role::Lead);
        lead.claude_args = vec!["--settings".into(), settings.display().to_string()];
        lead.process = Some(PANE_CLAUDE);
        let exposed = format!(
            "warning herd h sandbox repo: its worktree {} is inside {}, which Claude Code's \
             sandbox opens to writes, so the herd's other worktrees and main checkout there are \
             writable; fix: move its repo out of it",
            root.join("proj-worktrees/lead-h").display(),
            root.display()
        );
        (lead, exposed)
    }

    #[test]
    fn a_leads_pin_judges_it_only_while_its_claimed_claude_lives() {
        let mut m = machine(&ALL);
        let (lead, exposed) = pinned_lead(&mut m, Path::new("/srv/elsewhere"));
        let pin_warned = |found: &[String]| found.iter().any(|p| p.contains("sandbox temp dir"));

        m.ledger(std::slice::from_ref(&lead));
        let found = problems(&m, &herdr());
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        // A Claude that exited unretired: the next revive pins this env.
        let mut dead = lead.clone();
        dead.process = Some(crate::ledger::Process {
            pid: 30,
            start: 999,
        });
        m.ledger(&[dead]);
        let found = problems(&m, &herdr());
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");

        // No Claude claimed, nor herdr's agent in its pane: dead too.
        let mut unclaimed = lead.clone();
        unclaimed.process = None;
        m.ledger(&[unclaimed]);
        let found = problems(&m, &herdr());
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");

        // A Claude this process can't see, as from a sandbox's own pid
        // namespace, still runs while herdr lists its agent.
        let mut hidden = lead.clone();
        hidden.process = Some(crate::ledger::Process {
            pid: 77,
            start: 700,
        });
        m.ledger(&[hidden.clone()]);
        let running = herdr().with_live_agent(Some("lead-h"), None, "w1:p1");
        let found = problems(&m, &running);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        // Where herdr doesn't answer, it may still run under its pin.
        let mut silent = herdr();
        silent.unreachable = true;
        let found = problems(&m, &silent);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");
    }

    #[test]
    fn a_live_claimed_claude_is_judged_by_its_command_line() {
        let mut m = machine(&ALL);
        let (lead, exposed) = pinned_lead(&mut m, Path::new("/srv/elsewhere"));
        let pin_warned = |found: &[String]| found.iter().any(|p| p.contains("sandbox temp dir"));
        m.ledger(std::slice::from_ref(&lead));

        // No command line to read: it may run under its pin.
        let found = problems(&m, &herdr());
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        let mut args = vec!["claude", "--resume", "s"];
        args.extend(lead.claude_args.iter().map(String::as_str));
        m.procs.set_cmdline(PANE_CLAUDE.pid, &args);
        let found = problems(&m, &herdr());
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        // herdr's own resume drops the settings, and its hook claims it all the same.
        m.procs
            .set_cmdline(PANE_CLAUDE.pid, &["claude", "--resume", "s"]);
        let found = problems(&m, &herdr());
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");
    }

    #[test]
    fn a_lead_herdr_still_lists_is_dead_where_its_pane_shows_no_claude() {
        let mut m = machine(&ALL);
        let (mut lead, exposed) = pinned_lead(&mut m, Path::new("/srv/elsewhere"));
        let pin_warned = |found: &[String]| found.iter().any(|p| p.contains("sandbox temp dir"));
        let running = herdr();
        lead.pane_id = running.add_tab("w1", "lead-h", m.dir.path(), false);
        let running = running.with_live_agent(Some("lead-h"), None, &lead.pane_id);
        lead.process = Some(crate::ledger::Process {
            pid: 77,
            start: 700,
        });
        m.ledger(std::slice::from_ref(&lead));

        // After a herdr restart, before a client attaches: the agent is listed, its pane has no runtime.
        running.resume_pending(&lead.pane_id, None, 0);
        let found = problems(&m, &running);
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");

        // A pane shell this process sees puts the claimed Claude in its sight too.
        let restored = herdr();
        let pane = restored.add_tab("w1", "lead-h", m.dir.path(), false);
        assert_eq!(pane, lead.pane_id);
        restored.set_shell_pid(&pane, Some(20));
        let restored = restored.with_live_agent(Some("lead-h"), None, &pane);
        let found = problems(&m, &restored);
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");

        // A pane shell hidden from it, as in a sandbox's own pid namespace, hides its Claude too.
        restored.set_shell_pid(&pane, Some(88));
        let found = problems(&m, &restored);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");
    }

    /// lead-h with a claim that died, listed by a herdr whose pane for it has
    /// the shell and Claude [`crate::process::FakeProcs::pane`] runs.
    fn lead_resumed_unclaimed(m: &mut Machine) -> (AgentRecord, String, FakeHerdr) {
        let (mut lead, exposed) = pinned_lead(m, Path::new("/srv/elsewhere"));
        let herdr = herdr();
        lead.pane_id = herdr.add_tab("w1", "lead-h", m.dir.path(), false);
        lead.process = Some(crate::ledger::Process {
            pid: 77,
            start: 700,
        });
        m.ledger(std::slice::from_ref(&lead));
        herdr.set_shell_pid(&lead.pane_id, Some(20));
        herdr.set_foreground_pids(&lead.pane_id, &[PANE_CLAUDE.pid]);
        let herdr = herdr.with_live_agent(Some("lead-h"), None, &lead.pane_id);
        (lead, exposed, herdr)
    }

    #[test]
    fn a_revived_lead_no_claude_has_claimed_yet_is_judged_by_its_pin() {
        let mut m = machine(&ALL);
        let (mut lead, exposed, herdr) = lead_resumed_unclaimed(&mut m);
        // Revive cleared the claim, and its Claude isn't in the foreground yet.
        lead.process = None;
        m.ledger(std::slice::from_ref(&lead));
        herdr.set_foreground_pids(&lead.pane_id, &[20]);

        let found = problems(&m, &herdr);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(
            found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
    }

    #[test]
    fn a_resumed_claude_of_a_lead_with_no_claim_is_judged_by_its_command_line() {
        let mut m = machine(&ALL);
        let (mut lead, exposed, herdr) = lead_resumed_unclaimed(&mut m);
        let pin_warned = |found: &[String]| found.iter().any(|p| p.contains("sandbox temp dir"));
        lead.process = None;
        m.ledger(std::slice::from_ref(&lead));

        // No command line to read: it may run under its pin.
        let found = problems(&m, &herdr);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        let mut args = vec!["claude", "--resume", "s"];
        args.extend(lead.claude_args.iter().map(String::as_str));
        m.procs.set_cmdline(PANE_CLAUDE.pid, &args);
        let found = problems(&m, &herdr);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        // Revive's Claude never claimed, then herdr restarted and resumed it bare.
        m.procs
            .set_cmdline(PANE_CLAUDE.pid, &["claude", "--resume", "s"]);
        let found = problems(&m, &herdr);
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");
    }

    #[test]
    fn a_lead_whose_pane_herdr_wedges_reading_is_judged_by_its_pin() {
        let mut m = machine(&ALL);
        let (lead, exposed, mut herdr) = lead_resumed_unclaimed(&mut m);
        herdr.set_foreground_pids(&lead.pane_id, &[20]);
        herdr.hang_pane_pids = true;

        let found = problems(&m, &herdr);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(
            found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
    }

    #[test]
    fn a_claimed_lead_whose_visible_pane_lists_no_process_is_judged_by_this_env() {
        let mut m = machine(&ALL);
        let (lead, exposed, herdr) = lead_resumed_unclaimed(&mut m);
        herdr.set_foreground_pids(&lead.pane_id, &[]);

        let found = problems(&m, &herdr);
        assert!(found.contains(&exposed), "{found:?}");
        assert!(
            !found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
    }

    #[test]
    fn a_resumed_claude_not_claimed_yet_is_judged_by_its_command_line() {
        let mut m = machine(&ALL);
        let (lead, exposed, herdr) = lead_resumed_unclaimed(&mut m);
        let pin_warned = |found: &[String]| found.iter().any(|p| p.contains("sandbox temp dir"));

        // Relaunched with the lead's settings, so under their pin.
        let mut args = vec!["claude", "--resume", "s"];
        args.extend(lead.claude_args.iter().map(String::as_str));
        m.procs.set_cmdline(PANE_CLAUDE.pid, &args);
        let found = problems(&m, &herdr);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(pin_warned(&found), "{found:?}");

        // herdr's own resume drops them, so nothing pins its temp dir.
        m.procs
            .set_cmdline(PANE_CLAUDE.pid, &["claude", "--resume", "s"]);
        let found = problems(&m, &herdr);
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");

        // Another process's `--settings` doesn't make it the lead's Claude.
        m.procs.set_cmdline(20, &args);
        herdr.set_foreground_pids(&lead.pane_id, &[20]);
        let found = problems(&m, &herdr);
        assert!(found.contains(&exposed), "{found:?}");
        assert!(!pin_warned(&found), "{found:?}");
    }

    #[test]
    fn a_resumed_claude_whose_command_line_cant_be_read_is_judged_by_its_pin() {
        let mut m = machine(&ALL);
        let (_, exposed, herdr) = lead_resumed_unclaimed(&mut m);

        let found = problems(&m, &herdr);
        assert!(!found.contains(&exposed), "{found:?}");
        assert!(
            found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
    }

    #[test]
    fn a_pin_for_a_lead_the_ledger_lacks_is_judged_by_this_env() {
        let mut m = machine(&ALL);
        let (_, exposed) = pinned_lead(&mut m, Path::new("/srv/elsewhere"));
        let found = problems(&m, &herdr());
        assert!(found.contains(&exposed), "{found:?}");
        assert!(
            !found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
    }

    #[test]
    fn an_unreadable_ledger_judges_a_lead_by_its_pin() {
        let mut m = machine(&ALL);
        let root = m.dir.path().join(crate::test_fakes::claude_uid_dir());
        let (_, exposed) = pinned_lead(&mut m, &root);
        let elsewhere = tempfile::tempdir().unwrap();
        m.setup.as_mut().unwrap().paths.env =
            crate::test_fakes::claude_tmpdir_env(elsewhere.path());
        std::fs::create_dir_all(m.state()).unwrap();
        std::fs::write(m.state().join("ledger.json"), "not json").unwrap();

        let found = problems(&m, &herdr());
        assert!(found.contains(&exposed), "{found:?}");
        assert!(
            !found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );

        // Without a pin, it is left unjudged rather than judged by this env.
        let settings = m.dir.path().join("config/sandbox/lead-h.json");
        std::fs::write(&settings, r#"{"env": {}}"#).unwrap();
        m.setup.as_mut().unwrap().paths.env = crate::test_fakes::claude_tmpdir_env(m.dir.path());
        let checks = m.checks(None, &herdr()).unwrap();
        let lines: Vec<_> = text(&checks, true).lines().map(str::to_string).collect();
        assert!(
            lines.contains(
                &"info herd h sandbox repo: not checked: doctor can't tell whether lead-h runs, \
                  and its settings pin no temp dir to judge it by"
                    .to_string()
            ),
            "{lines:?}"
        );
        assert!(!lines.contains(&exposed), "{lines:?}");
    }

    #[test]
    fn a_pin_through_a_symlink_to_this_envs_temp_dir_is_no_mismatch() {
        let mut m = machine(&ALL);
        let link = m.dir.path().join("link");
        std::os::unix::fs::symlink(m.dir.path(), &link).unwrap();
        let (lead, _) = pinned_lead(&mut m, &link);
        m.ledger(&[lead]);

        let found = problems(&m, &herdr());
        let through_link = format!(
            "inside {}, which",
            link.join(crate::test_fakes::claude_uid_dir()).display()
        );
        assert!(found.iter().any(|p| p.contains(&through_link)), "{found:?}");
        assert!(
            !found.iter().any(|p| p.contains("sandbox temp dir")),
            "{found:?}"
        );
    }

    #[test]
    fn zero_byte_sandbox_placeholders_for_a_leads_settings_are_no_finding() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n",
                repo.to_str().unwrap()
            ),
        );
        user_settings(&m, "");
        let claude = crate::worktree::worktree_path(&repo, "lead-h").join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        for name in ["settings.json", "settings.local.json"] {
            std::fs::write(claude.join(name), "").unwrap();
        }

        let problems = problems(&m, &herdr());

        assert!(
            !problems.iter().any(|p| p.contains("can't parse it")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_herd_files_lead_arg_outside_the_allowlist_fails_under_require_and_warns_under_prefer() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        let lead = |mode: &str| {
            format!(
                "repo = {:?}\nargs = [\"--model\", \"opus\", \"--add-dir\", \"/srv\"]\n\
                 [lead]\nprompt = \"go\"\nmerge = true\nsandbox = \"{mode}\"\n",
                repo.to_str().unwrap()
            )
        };

        m.herd_file("h", &lead("require"));
        assert_eq!(
            problems(&m, &herdr()),
            [
                "failure herd h lead args: --add-dir /srv, from herd h's args; fix: give herd h \
              a [lead].args without it, since its workers take the herd's args too (a lead \
              takes only --model, --effort, --verbose and --permission-mode default, manual, auto \
              or plan), or loopherd herd set h lead.sandbox '\"prefer\"' to start its lead with it \
              as a warning"
            ]
        );

        m.herd_file("h", &lead("prefer"));
        let problems = problems(&m, &herdr());
        assert!(
            problems.contains(
                &"warning herd h lead args: --add-dir /srv, from herd h's args; fix: give herd \
                  h a [lead].args without it, since its workers take the herd's args too (a \
                  lead takes only --model, --effort, --verbose and --permission-mode default, manual, \
                  auto or plan)"
                    .to_string()
            ),
            "{problems:?}"
        );
    }

    #[test]
    fn a_herd_files_lead_settings_flag_fails_even_under_prefer() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nsandbox = \"prefer\"\n\
                 args = [\"--settings\", \"x.json\"]\n",
                repo.to_str().unwrap()
            ),
        );

        let problems = problems(&m, &herdr());

        assert!(
            problems.iter().any(|p| p.starts_with(
                "failure herd h lead args: lead-h's args pass --settings, which its sandbox's \
                 settings file takes;"
            )),
            "{problems:?}"
        );
        assert!(
            !problems
                .iter()
                .any(|p| p.starts_with("warning herd h lead args")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_launch_flag_in_the_herds_args_points_to_lead_args_not_dropping_it() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\nargs = [\"--settings\", \"x.json\"]\n\
                 [lead]\nprompt = \"go\"\nmerge = true\n",
                repo.to_str().unwrap()
            ),
        );

        let problems = problems(&m, &herdr());

        let fixes = "give herd h a [lead].args without it, since its workers take the herd's \
                     args too, and put those settings in ~/.claude/settings.json; fix: give herd \
                     h a [lead].args without it, since its workers take the herd's args too";
        assert!(
            problems.iter().any(|p| p.starts_with(
                "failure herd h lead args: lead-h's args pass --settings, which its sandbox's \
                 settings file takes;"
            ) && p.ends_with(fixes)),
            "{problems:?}"
        );
    }

    #[test]
    fn a_launch_flag_in_lead_args_says_to_drop_it_from_lead_args() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n\
                 args = [\"--settings\", \"x.json\", \"--strict-mcp-config\"]\n",
                repo.to_str().unwrap()
            ),
        );

        let problems: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("failure herd h lead args"))
            .collect();

        assert_eq!(
            problems,
            [
                "failure herd h lead args: lead-h's args pass --settings, which its sandbox's \
                 settings file takes; drop it from [lead].args, and put those settings in \
                 ~/.claude/settings.json; fix: drop it",
                "failure herd h lead args: lead-h's args pass --strict-mcp-config, which its \
                 launch takes; drop it from [lead].args, and name the servers it may use in \
                 [lead] mcp_servers; fix: drop it",
            ]
        );
    }

    #[test]
    fn every_disallowed_lead_arg_is_reported_beside_each_launch_flag() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n\
                 args = [\"--settings\", \"x.json\", \"--strict-mcp-config\", \
                 \"--add-dir\", \"/srv\", \"--verbose\", \
                 \"--disallowedTools=Artifact,mcp__*\"]\n",
                repo.to_str().unwrap()
            ),
        );

        let problems: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.starts_with("failure herd h lead args"))
            .collect();

        let starts = [
            "failure herd h lead args: lead-h's args pass --settings,",
            "failure herd h lead args: lead-h's args pass --strict-mcp-config,",
            "failure herd h lead args: --add-dir /srv, from [lead].args; fix: drop it (",
            "failure herd h lead args: --disallowedTools=Artifact,mcp__*, from [lead].args; \
             fix: drop it (",
        ];
        assert_eq!(problems.len(), starts.len(), "{problems:?}");
        for (problem, start) in problems.iter().zip(starts) {
            assert!(problem.starts_with(start), "{problems:?}");
        }
    }

    #[test]
    fn user_settings_that_loosen_a_leads_sandbox_show_even_while_its_credentials_are_missing() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 [worker]\nsandbox = \"require\"\n",
                repo.to_str().unwrap()
            ),
        );
        let file = user_settings(&m, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);

        let problems = problems(&m, &herdr());

        assert!(
            problems.contains(&format!(
                "failure herd h sandbox settings: {}: sandbox.excludedCommands runs \
                 \"docker *\" outside it; fix: remove it; a credentials lead never starts with \
                 it, so the other way is loopherd herd set h lead.merge_guard '\"hook\"'",
                file.display()
            )),
            "{problems:?}"
        );
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// `herd`'s repo as a checkout whose origin is `slug` on github.com, with
    /// an issue template whose checks run as `account`.
    fn github_herd(m: &Machine, herd: &str, slug: &str, account: &str) -> PathBuf {
        let repo = m.dir.path().join(format!("repos/{herd}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{slug}.git"),
            ],
        );
        m.herd_file(
            herd,
            &format!(
                "repo = {:?}\n[template.issue]\nparams = []\nprompt = \"go\"\n\
                 done = \"GH_TOKEN=$(gh auth token --user {account}) gh issue view 1\"\n",
                repo.to_str().unwrap()
            ),
        );
        repo
    }

    fn untrusted(m: &Machine, dirs: &[&Path]) {
        let projects: serde_json::Map<String, Value> = dirs
            .iter()
            .map(|dir| {
                let key = std::fs::canonicalize(dir).unwrap().display().to_string();
                (key, json!({"hasTrustDialogAccepted": false}))
            })
            .collect();
        let config = json!({ "projects": projects });
        std::fs::write(&m.paths().claude_json, config.to_string()).unwrap();
    }

    fn hide_claude_credentials(m: &Machine, target: &str) {
        let dir = m.paths().home.join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(target, dir.join(".credentials.json")).unwrap();
    }

    #[test]
    fn a_sandbox_hiding_the_credentials_warns_instead_of_failing_a_logged_in_claude() {
        let mut m = machine(&ALL);
        m.logins.claude = false;
        hide_claude_credentials(&m, "/dev/null");
        assert!(problems(&m, &herdr()).contains(
            &"warning claude login: Claude's sign-in is hidden from this sandbox, so this check \
               didn't run; fix: run loopherd doctor from your own shell"
                .to_string()
        ));
    }

    #[test]
    fn a_readable_credentials_file_that_says_logged_out_still_fails() {
        let mut m = machine(&ALL);
        m.logins.claude = false;
        let file = m.paths().home.join("creds.json");
        std::fs::write(&file, "{}").unwrap();
        hide_claude_credentials(&m, file.to_str().unwrap());
        assert!(
            problems(&m, &herdr()).contains(
                &"failure claude login: Claude isn't logged in; fix: run `claude`, then `/login`"
                    .to_string()
            )
        );
    }

    #[test]
    fn a_hidden_credentials_file_does_not_hide_a_logged_in_claude() {
        let m = machine(&ALL);
        hide_claude_credentials(&m, "/dev/null");
        let checks = m.checks(None, &herdr()).unwrap();
        let claude = checks.iter().find(|c| c.name == "claude login").unwrap();
        assert_eq!(claude.status, Status::Ok);
    }

    #[test]
    fn credentials_hidden_as_an_empty_file_warns_instead_of_failing_a_logged_in_claude() {
        let mut m = machine(&ALL);
        m.logins.claude = false;
        let file = m.paths().home.join("empty");
        std::fs::write(&file, "").unwrap();
        hide_claude_credentials(&m, file.to_str().unwrap());
        assert!(problems(&m, &herdr()).contains(
            &"warning claude login: Claude's sign-in is hidden from this sandbox, so this check \
               didn't run; fix: run loopherd doctor from your own shell"
                .to_string()
        ));
    }

    #[test]
    fn without_a_claude_config_the_login_check_fails_without_asking_claude() {
        let m = machine(&ALL);
        let file = m.paths().claude_json.clone();
        std::fs::remove_file(&file).unwrap();
        let checks = checks(
            &m.install,
            &m.setup,
            None,
            &herdr(),
            &m.procs,
            &m.logins,
            &Expiring(&[], None),
        )
        .unwrap();
        let claude = checks.iter().find(|c| c.name == "claude login").unwrap();
        assert_eq!(
            (claude.status, claude.detail.as_str(), claude.fix.as_deref()),
            (
                Status::Failure,
                format!(
                    "Claude has never run here: {} doesn't exist",
                    file.display()
                )
                .as_str(),
                Some("run `claude`, then `/login`"),
            )
        );
        assert!(!file.exists());
    }

    #[test]
    fn claude_not_logged_in_fails_naming_claude_then_login() {
        let mut m = machine(&ALL);
        m.logins.claude = false;
        assert!(
            problems(&m, &herdr()).contains(
                &"failure claude login: Claude isn't logged in; fix: run `claude`, then `/login`"
                    .to_string()
            )
        );
    }

    #[test]
    fn a_github_herd_whose_account_has_no_gh_login_fails_naming_gh_auth_login() {
        let mut m = machine(&ALL);
        github_herd(&m, "h", "acme/widgets", "junderdo");
        m.logins.gh = Ok(vec!["someone-else".into()]);
        let expected = "failure herd h gh: gh has no login for junderdo; fix: run `gh auth login` \
                        and sign in as junderdo";
        assert!(problems(&m, &herdr()).contains(&expected.to_string()));
    }

    #[test]
    fn a_github_herd_signed_in_as_its_account_is_ok() {
        let mut m = machine(&ALL);
        github_herd(&m, "h", "acme/widgets", "junderdo");
        m.logins.gh = Ok(vec!["junderdo".into()]);
        let checks = m.checks(None, &herdr()).unwrap();
        let gh = checks.iter().find(|c| c.name == "herd h gh").unwrap();
        assert_eq!(
            (gh.status, gh.detail.as_str()),
            (Status::Ok, "logged in as junderdo")
        );
    }

    #[test]
    fn a_herd_without_a_github_repo_runs_no_gh_check() {
        let mut m = machine(&ALL);
        m.herd("h");
        m.logins.gh = Ok(vec![]);
        let checks = m.checks(None, &herdr()).unwrap();
        assert!(checks.iter().all(|c| c.name != "herd h gh"));
    }

    #[test]
    fn a_herd_checkout_claude_doesnt_trust_warns_naming_the_accept() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        untrusted(&m, &[&repo]);
        assert!(problems(&m, &herdr()).contains(&format!(
            "warning herd h trust: Claude doesn't trust {repo}; fix: run `claude` in {repo} once \
             and accept",
            repo = repo.display()
        )));
    }

    #[test]
    fn a_misspelled_trust_says_to_start_claude_at_the_exact_key_which_clears_it() {
        let m = machine(&ALL);
        let repo = std::fs::canonicalize(m.herd("h")).unwrap();
        let trust = crate::trust::Trust::of(m.paths()).with_windows_keys();
        let key = repo.to_str().unwrap();
        let cwd = key.replace('/', r"\");
        let mut projects = json!({ &cwd: {"hasTrustDialogAccepted": true} });
        let write = |projects: &Value| {
            let config = json!({ "projects": projects });
            std::fs::write(&m.paths().claude_json, config.to_string()).unwrap();
        };
        write(&projects);

        let check = checkout_trust_check(&trust, "herd h trust", &repo);

        assert_eq!(check.status, Status::Warning);
        assert_eq!(
            check.detail,
            format!(
                "Claude doesn't trust {key}: it is trusted only as {cwd:?}, a spelling Claude \
                 doesn't look up"
            )
        );
        assert_eq!(
            check.fix.unwrap(),
            format!(
                "from PowerShell or cmd, not VS Code, run `claude` in {cwd}, spelled exactly so, \
                 and accept: Claude must hold the key {key:?}"
            )
        );

        projects[key] = json!({"hasTrustDialogAccepted": true});
        write(&projects);
        let check = checkout_trust_check(&trust, "herd h trust", &repo);
        assert_eq!(check.status, Status::Ok, "{}", check.detail);
    }

    #[test]
    fn an_absent_claude_json_isnt_taken_as_hidden_by_the_trust_checks() {
        let m = machine_with_a_gone_trusted_clone();
        let file = m.paths().claude_json.clone();
        std::fs::remove_file(&file).unwrap();

        let checkouts = checkout_trust_checks(m.paths(), None);

        let [check] = &checkouts[..] else {
            panic!("{} checks", checkouts.len());
        };
        assert_eq!(check.status, Status::Warning);
        assert!(
            check.detail.starts_with("Claude doesn't trust "),
            "{}",
            check.detail
        );
        let clones: Vec<String> = (trust_checks(m.paths()).into_iter())
            .map(|c| c.detail)
            .collect();
        assert_eq!(clones, Vec::<String>::new());
        assert!(!file.exists());
    }

    #[test]
    fn a_trusted_herd_checkout_is_ok_under_verbose() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        let out = text(&m.checks(None, &herdr()).unwrap(), true);
        assert!(
            out.contains(&format!("ok herd h trust: {}\n", repo.display())),
            "{out}"
        );
    }

    #[test]
    fn a_herd_checkout_under_a_trusted_parent_is_ok() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        let parent = std::fs::canonicalize(repo.parent().unwrap()).unwrap();
        let config = json!({"projects": {
            parent.to_str().unwrap(): {"hasTrustDialogAccepted": true},
            std::fs::canonicalize(&repo).unwrap().to_str().unwrap(): {"hasTrustDialogAccepted": false},
        }});
        std::fs::write(&m.paths().claude_json, config.to_string()).unwrap();
        let checks = m.checks(None, &herdr()).unwrap();
        let trust = checks.iter().find(|c| c.name == "herd h trust").unwrap();
        assert_eq!(trust.status, Status::Ok, "{}", trust.detail);
    }

    #[test]
    fn a_trusted_home_folder_doesnt_trust_a_checkout_under_it() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        let home = std::fs::canonicalize(&m.paths().home).unwrap();
        let config = json!({"projects": {
            home.to_str().unwrap(): {"hasTrustDialogAccepted": true},
            std::fs::canonicalize(&repo).unwrap().to_str().unwrap(): {"hasTrustDialogAccepted": false},
        }});
        std::fs::write(&m.paths().claude_json, config.to_string()).unwrap();
        let checks = m.checks(None, &herdr()).unwrap();
        let trust = checks.iter().find(|c| c.name == "herd h trust").unwrap();
        assert_eq!(trust.status, Status::Warning, "{}", trust.detail);
    }

    #[test]
    fn a_herd_argument_narrows_the_trust_checks_to_that_herd() {
        let m = machine(&ALL);
        let one = m.herd("one");
        m.herd("two");
        untrusted(&m, &[&one]);
        assert!(
            problems_on(&m, Some("one"), &herdr())
                .iter()
                .any(|l| l.starts_with("warning herd one trust:"))
        );
        assert!(
            problems_on(&m, Some("two"), &herdr())
                .iter()
                .all(|l| !l.contains("herd one trust"))
        );
    }

    #[test]
    fn a_user_scope_hidden_by_a_credentials_sandbox_warns_that_the_check_didnt_run() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nmcp_servers = [\"trello\"]\n",
                repo.to_str().unwrap()
            ),
        );
        let file = m.paths().home.join(".claude.json");
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/dev/null", &file).unwrap();

        assert_eq!(
            problems(&m, &herdr()),
            [
                format!(
                    "warning herd h trust: {} is hidden from this sandbox, so this check didn't \
                     run; fix: run loopherd doctor from your own shell",
                    file.display()
                ),
                format!(
                    "warning herd h mcp_servers: {} is hidden from this sandbox, so this check \
                     didn't run; fix: run loopherd doctor from your own shell",
                    file.display()
                ),
            ]
        );
    }

    #[test]
    fn trust_in_gone_clones_hidden_by_a_credentials_sandbox_warns_that_the_check_didnt_run() {
        let m = machine(&ALL);
        std::fs::create_dir_all(m.state()).unwrap();
        let gone = m.dir.path().join("gone-clone");
        std::fs::write(
            m.state().join("trusted.json"),
            json!([gone.to_str().unwrap()]).to_string(),
        )
        .unwrap();
        let file = m.paths().claude_json.clone();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/dev/null", &file).unwrap();
        assert!(problems(&m, &herdr()).contains(&format!(
            "warning trusted clones: {} is hidden from this sandbox, so this check didn't run; \
             fix: run loopherd doctor from your own shell",
            file.display()
        )));
    }

    /// A machine with herd `h` and a gone trusted clone, so both trust
    /// checks read `.claude.json`.
    fn machine_with_a_gone_trusted_clone() -> Machine {
        let m = machine(&ALL);
        m.herd("h");
        std::fs::create_dir_all(m.state()).unwrap();
        let gone = m.dir.path().join("gone-clone");
        std::fs::write(
            m.state().join("trusted.json"),
            json!([gone.to_str().unwrap()]).to_string(),
        )
        .unwrap();
        m
    }

    fn assert_trust_checks_hidden(problems: &[String], file: &Path) {
        for check in ["herd h trust", "trusted clones"] {
            assert!(
                problems.contains(&format!(
                    "warning {check}: {} is hidden from this sandbox, so this check didn't run; \
                     fix: run loopherd doctor from your own shell",
                    file.display()
                )),
                "{problems:?}"
            );
        }
    }

    fn running_as_root() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_claude_json_this_process_cant_open_warns_that_the_trust_checks_didnt_run() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            eprintln!("skipped: root reads a mode 000 file");
            return;
        }
        let m = machine_with_a_gone_trusted_clone();
        let file = m.paths().claude_json.clone();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();

        assert_trust_checks_hidden(&problems(&m, &herdr()), &file);
    }

    /// Gives `dir` back its search bit when dropped, so its tempdir can be removed.
    struct Searchable(PathBuf);

    impl Drop for Searchable {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    #[test]
    fn a_claude_json_this_process_cant_even_stat_warns_that_the_trust_checks_didnt_run() {
        use std::os::unix::fs::PermissionsExt;
        let m = machine_with_a_gone_trusted_clone();
        let file = m.paths().claude_json.clone();
        let dir = m.dir.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        std::fs::rename(&file, dir.join(".claude.json")).unwrap();
        std::os::unix::fs::symlink(dir.join(".claude.json"), &file).unwrap();
        let _searchable = Searchable(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o600)).unwrap();
        if file.try_exists().is_ok() {
            eprintln!("skipped: this process stats past a dir without its search bit");
            return;
        }

        assert_trust_checks_hidden(&problems(&m, &herdr()), &file);
    }

    #[test]
    fn a_user_scope_this_process_cant_open_outside_a_sandbox_still_fails_the_mcp_check() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            eprintln!("skipped: root reads a mode 000 file");
            return;
        }
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\nmcp_servers = [\"trello\"]\n",
                repo.to_str().unwrap()
            ),
        );
        let file = m.paths().home.join(".claude.json");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();

        let problems = problems(&m, &herdr());

        assert!(
            problems
                .iter()
                .any(|l| l.starts_with("failure herd h mcp_servers: ")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_leads_mcp_server_missing_from_the_user_scope_fails() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge = true\n\
                 mcp_servers = [\"playwright\", \"trello\"]\n",
                repo.to_str().unwrap()
            ),
        );
        let file = m.paths().home.join(".claude.json");
        std::fs::write(
            &file,
            r#"{"mcpServers": {"playwright": {"command": "npx"}}}"#,
        )
        .unwrap();

        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h mcp_servers: \"trello\" isn't in your user scope in {}, so its \
                 lead isn't started; fix: claude mcp add --scope user trello …, or drop it \
                 from [lead] mcp_servers",
                file.display()
            )]
        );
    }

    #[test]
    fn a_sandboxed_workers_mcp_server_missing_from_the_user_scope_fails_and_an_off_herds_isnt() {
        let m = machine(&ALL);
        for (herd, worker) in [("h", "require"), ("plain", "off")] {
            let repo = m.herd(herd);
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
                     [worker]\nsandbox = \"{worker}\"\nmcp_servers = [\"trello\"]\n",
                    repo.to_str().unwrap()
                ),
            );
        }
        let file = m.paths().home.join(".claude.json");

        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h worker mcp_servers: \"trello\" isn't in your user scope in {}, \
                 so a sandboxed worker isn't started; fix: claude mcp add --scope user trello \
                 …, or drop it from [worker] mcp_servers",
                file.display()
            )]
        );
    }

    #[test]
    fn a_sandboxed_workers_args_outside_the_allowlist_fail_under_require_and_warn_under_prefer() {
        let m = machine(&ALL);
        for (herd, worker) in [("req", "require"), ("pre", "prefer"), ("plain", "off")] {
            let repo = m.herd(herd);
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\nargs = [\"--add-dir\", \"/a\"]\n[template.t]\nparams = []\n\
                     prompt = \"go\"\nargs = [\"--settings\", \"s.json\"]\n\
                     [worker]\nsandbox = \"{worker}\"\n",
                    repo.to_str().unwrap()
                ),
            );
        }

        let problems = problems(&m, &herdr());

        let allowed = crate::sandbox::ALLOWED_ARGS;
        assert_eq!(
            problems
                .iter()
                .filter(|p| p.contains("worker args"))
                .cloned()
                .collect::<Vec<_>>(),
            [
                "failure herd pre worker args: --settings, from template t's args, which a \
                 sandboxed worker's launch takes; fix: drop it, and put those settings in \
                 ~/.claude/settings.json"
                    .to_string(),
                format!(
                    "warning herd pre worker args: --add-dir /a, from herd pre's args; fix: drop \
                     it (a sandboxed worker takes only {allowed})"
                ),
                "failure herd req worker args: --settings, from template t's args, which a \
                 sandboxed worker's launch takes; fix: drop it, and put those settings in \
                 ~/.claude/settings.json"
                    .to_string(),
                format!(
                    "failure herd req worker args: --add-dir /a, from herd req's args; fix: drop \
                     it (a sandboxed worker takes only {allowed}), or loopherd herd set req \
                     worker.sandbox '\"prefer\"' to start its workers with it as a warning"
                ),
            ]
        );
    }

    #[test]
    fn a_herd_whose_lead_has_merge_off_on_hook_is_warned() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\n",
                repo.to_str().unwrap()
            ),
        );
        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd h merge_guard: hook: its lead holds your GitHub credentials, so \
                 its merges and force-pushes are stopped only for an honest lead; \
                 fix: loopherd herd set h worker.sandbox '\"require\"', then loopherd herd set \
                 h lead.merge_guard '\"credentials\"', then loopherd merge-guard h"
            ]
        );
    }

    #[test]
    fn a_hook_herd_whose_workers_already_require_the_sandbox_is_told_only_to_switch_the_guard() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\n[worker]\nsandbox = \"require\"\n",
                repo.to_str().unwrap()
            ),
        );
        assert!(
            problems(&m, &herdr()).contains(
                &"warning herd h merge_guard: hook: its lead holds your GitHub credentials, so \
                  its merges and force-pushes are stopped only for an honest lead; \
                  fix: loopherd herd set h lead.merge_guard '\"credentials\"', then loopherd \
                  merge-guard h"
                    .to_string()
            ),
            "{:?}",
            problems(&m, &herdr())
        );
    }

    fn add_people(m: &Machine, names: &[&str]) {
        let trust = crate::serve::Trust::at(m.paths().config_dir().join("authority"));
        trust.adopt().unwrap();
        for name in names {
            trust
                .issue(std::time::SystemTime::now(), Some(name))
                .unwrap();
        }
    }

    const SHARED_HOST_CREDENTIALS: &str = "warning herd h people: 2 people share this authority, \
         and every member pushes and merges with this host's credentials (D278), whoever asked; \
         fix: loopherd herd set h worker.sandbox '\"require\"', then loopherd herd set h \
         lead.merge_guard '\"credentials\"' with merge off, so no member holds credentials that \
         merge";

    #[test]
    fn an_unled_herd_on_an_authority_with_two_people_is_warned_of_the_hosts_credentials() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file("h", &format!("repo = {:?}\n", repo.to_str().unwrap()));
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());

        add_people(&m, &["bob"]);

        assert_eq!(problems(&m, &herdr()), [SHARED_HOST_CREDENTIALS]);
    }

    #[test]
    fn a_herd_on_a_remote_authority_is_warned_of_the_hosts_credentials_by_that_authoritys_people() {
        let shared = |people: serde_json::Value| {
            let m = machine(&ALL);
            let repo = m.herd("h");
            m.herd_file("h", &format!("repo = {:?}\n", repo.to_str().unwrap()));
            let config = m.paths().config_dir().to_path_buf();
            let _remote = crate::test_fakes::RemoteAuthority::hosting(&config, people, "p-alice");
            problems(&m, &herdr()).contains(&SHARED_HOST_CREDENTIALS.to_string())
        };
        let people = crate::test_fakes::cloud_people();

        assert!(shared(json!([people[0], people[2], people[3]])));
        assert!(!shared(json!([people[0], people[3]])));
    }

    #[test]
    fn on_native_windows_a_shared_host_herd_is_told_to_move_to_wsl2_before_credentials() {
        let mut m = machine(&ALL);
        on_windows(&mut m);
        windows_lead(&m, "sandbox = \"prefer\"");
        add_people(&m, &["bob"]);

        let found: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("herd h people"))
            .collect();

        assert_eq!(
            found,
            [
                "warning herd h people: 2 people share this authority, and every member pushes \
                 and merges with this host's credentials (D278), whoever asked; fix: run the \
                 herd in WSL2, where loopherd herd set h worker.sandbox '\"require\"', then \
                 loopherd herd set h lead.merge_guard '\"credentials\"' with merge off leaves \
                 no member holding credentials that merge"
            ]
        );
    }

    fn herd_pushing_as(m: &Machine, push: &str) {
        named_herd_pushing_as(m, "h", push);
    }

    fn named_herd_pushing_as(m: &Machine, herd: &str, push: &str) {
        let repo = m.herd(herd);
        m.herd_file(
            herd,
            &format!(
                "repo = {:?}\n[template.issue]\nparams = []\n\
                 prompt = \"Push with `GH_TOKEN=$(gh auth token --user {push}) git push`.\"\n\
                 merged = \"GH_TOKEN=$(gh auth token --user acme) gh pr list\"\n",
                repo.to_str().unwrap()
            ),
        );
    }

    #[test]
    fn a_prompt_naming_the_herds_account_is_warned_of_once_two_people_share_the_authority() {
        let m = machine(&ALL);
        herd_pushing_as(&m, "acme");
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());

        add_people(&m, &["bob"]);

        let file = m.paths().definitions.location("h").unwrap();
        assert_eq!(
            problems(&m, &herdr()),
            [
                SHARED_HOST_CREDENTIALS.to_string(),
                format!(
                    "warning herd h prompt names acme: 2 people share this authority, and \
                     template issue's prompt runs gh as acme on whichever host runs it; \
                     fix: write {{gh_account}} for acme in those prompts ({}), or loopherd herd \
                     upgrade h for a herd init wrote",
                    file.display()
                )
            ]
        );
    }

    /// The names of `m`'s checks that warn of how many people share its authority.
    fn warned_of_people(m: &Machine, herd: Option<&str>) -> Vec<String> {
        let checks = m.checks(herd, &herdr()).unwrap().into_iter();
        let warned = checks.filter(|c| c.detail.contains("people share this authority"));
        warned.map(|c| c.name).collect()
    }

    #[test]
    fn on_a_joined_machine_only_a_shared_herd_is_warned_of_the_authoritys_people() {
        let m = machine(&ALL);
        named_herd_pushing_as(&m, "team", "acme");
        named_herd_pushing_as(&m, "solo", "acme");
        let config = m.paths().config_dir().to_path_buf();
        let people = crate::test_fakes::cloud_people();
        let _remote = crate::test_fakes::RemoteAuthority::hosting(&config, people, "p-alice");
        let url = crate::config::hosted_authority(&m.config())
            .unwrap()
            .unwrap();
        let joined = format!("authority = {url:?}\n{CONFIG}[shared]\nteam = true\n");
        std::fs::write(m.config(), joined).unwrap();

        let of_team = ["herd team people", "herd team prompt names acme"];
        assert_eq!(warned_of_people(&m, None), of_team);
        assert_eq!(warned_of_people(&m, Some("team")), of_team);
        assert_eq!(warned_of_people(&m, Some("solo")), Vec::<String>::new());
    }

    #[test]
    fn a_herd_on_a_machine_that_serves_is_warned_of_the_authoritys_people() {
        let m = machine(&ALL);
        herd_pushing_as(&m, "acme");
        add_people(&m, &["bob"]);
        let serves = format!("{CONFIG}[authority]\nlisten = \"127.0.0.1:7443\"\n");
        std::fs::write(m.config(), serves).unwrap();

        assert_eq!(
            warned_of_people(&m, None),
            ["herd h people", "herd h prompt names acme"]
        );
    }

    #[test]
    fn a_prompt_writing_gh_account_is_not_warned_of_on_a_shared_authority() {
        let m = machine(&ALL);
        herd_pushing_as(&m, "{gh_account}");

        add_people(&m, &["bob"]);

        assert_eq!(problems(&m, &herdr()), [SHARED_HOST_CREDENTIALS]);
    }

    #[test]
    fn a_prompt_writing_gh_account_on_a_herd_that_records_none_is_warned_of() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[template.issue]\nparams = []\nprompt = \"push as {{gh_account}}\"\n",
                repo.to_str().unwrap()
            ),
        );

        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd h gh_account: template issue's prompt writes {gh_account}, but \
                 herd h records no gh account; fix: record it as `gh_account = \"<login>\"` \
                 in the herd file"
            ]
        );
    }

    #[test]
    fn a_check_writing_gh_account_on_a_herd_that_records_none_is_warned_of() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[template.issue]\nparams = []\nprompt = \"go\"\n\
                 merged = \"GH_TOKEN=$(gh auth token --user {{gh_account}}) gh pr list\"\n",
                repo.to_str().unwrap()
            ),
        );

        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd h gh_account: template issue's merged writes {gh_account}, but \
                 herd h records no gh account; fix: record it as `gh_account = \"<login>\"` \
                 in the herd file"
            ]
        );
    }

    #[test]
    fn an_escaped_gh_account_on_a_herd_that_records_none_is_not_warned_of() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[template.issue]\nparams = []\nprompt = \"a literal {{{{gh_account}}}}\"\n",
                repo.to_str().unwrap()
            ),
        );

        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());
    }

    #[test]
    fn templates_whose_checks_run_gh_as_different_logins_are_warned_of() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[template.issue]\nparams = []\nprompt = \"go\"\n\
                 merged = \"GH_TOKEN=$(gh auth token --user acme) gh pr list\"\n\
                 [template.groom]\nparams = []\nprompt = \"go\"\n\
                 done = \"GH_TOKEN=$(gh auth token --user bob) gh pr list\"\n",
                repo.to_str().unwrap()
            ),
        );

        assert_eq!(
            problems(&m, &herdr()),
            [
                "warning herd h gh logins: templates' checks run gh as different logins: issue \
                 as acme, groom as bob, so herd h records acme; fix: run every template's done \
                 and merged as one login"
            ]
        );
    }

    #[test]
    fn a_hook_guarded_herd_on_a_shared_authority_gets_both_warnings() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\n",
                repo.to_str().unwrap()
            ),
        );
        add_people(&m, &["bob"]);

        let problems = problems(&m, &herdr());

        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.contains(&SHARED_HOST_CREDENTIALS.to_string()));
    }

    #[test]
    fn a_credentials_lead_missing_its_key_token_or_ssh_host_is_warned() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 [worker]\nsandbox = \"require\"\n",
                repo.to_str().unwrap()
            ),
        );
        let dir = m.dir.path().join("config/credentials");
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "warning herd h credentials: no deploy key at {}; fix: loopherd merge-guard h",
                dir.join("h.key").display()
            )]
        );

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("h.key"), "key").unwrap();
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "warning herd h credentials: no token at {}; fix: loopherd merge-guard h for how \
                 to create and store it",
                dir.join("h.token").display()
            )]
        );

        std::fs::write(dir.join("h.token"), "github_pat_1").unwrap();
        let human = m.dir.path().join(".ssh/config");
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "warning herd h credentials: {} doesn't include loopherd's ssh config before its \
                 first Host; fix: add Include ~/config/ssh/config as its first line",
                human.display()
            )]
        );

        std::fs::create_dir_all(human.parent().unwrap()).unwrap();
        std::fs::write(&human, "Host *\n  User me\nInclude ~/config/ssh/config\n").unwrap();
        assert!(problems(&m, &herdr())[0].contains("doesn't include"));

        std::fs::write(&human, "host=*\n  User me\nInclude ~/config/ssh/config\n").unwrap();
        assert!(problems(&m, &herdr())[0].contains("doesn't include"));

        let ours = m.dir.path().join("config/ssh/config");
        std::fs::write(
            &human,
            format!(
                "# mine\ninclude ~/.ssh/conf.d/* \"{}\"\nHost *\n",
                ours.display()
            ),
        )
        .unwrap();
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "warning herd h credentials: no current Host loopherd-h in {}; fix: loopherd \
                 merge-guard h",
                m.dir.path().join("config/ssh/config").display()
            )]
        );

        crate::credentials::write_host_block(m.paths(), "h").unwrap();
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());
    }

    /// Herd `h` on a repo whose `.gitattributes` holds `attributes`, with
    /// `a.psd` committed.
    fn on_a_lockable_repo(attributes: &str) -> (Machine, PathBuf) {
        let m = machine(&ALL);
        let repo = m.dir.path().join("repos/art");
        std::fs::create_dir_all(&repo).unwrap();
        crate::lfs_lock::fake::commit_files(
            &repo,
            &[(".gitattributes", attributes), ("a.psd", "x")],
        );
        m.herd_file("h", &format!("repo = {:?}\n", repo.to_str().unwrap()));
        (m, repo)
    }

    fn lfs_lines(m: &Machine, server: &crate::lfs_lock::fake::FakeLfs) -> Vec<String> {
        lfs_lock_checks(m.paths(), None, &server.as_user("me"))
            .iter()
            .map(|c| {
                format!(
                    "{} {}: {}; fix: {}",
                    serde_json::to_value(c.status).unwrap().as_str().unwrap(),
                    c.name,
                    c.detail,
                    c.fix.as_deref().unwrap_or("-")
                )
            })
            .collect()
    }

    #[test]
    fn a_repo_with_nothing_lockable_gets_no_lfs_lock_checks() {
        let (m, _) = on_a_lockable_repo("*.psd binary\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");
        server.without_lfs();

        assert_eq!(lfs_lines(&m, &server), Vec::<String>::new());
        assert_eq!(server.calls(), Vec::<String>::new());
    }

    #[test]
    fn a_repo_marking_a_pattern_lockable_before_any_file_matches_is_checked() {
        for marked in [
            "*.umap lockable\n",
            "# maps\n*.umap filter=lfs -text lockable",
        ] {
            let (m, _) = on_a_lockable_repo(marked);
            let server = crate::lfs_lock::fake::FakeLfs::new("o");
            server.without_lfs();

            let lines = lfs_lines(&m, &server);

            assert_eq!(lines.len(), 1, "{marked}: {lines:?}");
            assert!(lines[0].contains("git-lfs isn't installed"), "{lines:?}");
        }
    }

    #[test]
    fn a_repo_that_only_unmarks_or_comments_on_lockable_gets_no_lfs_lock_checks() {
        let (m, _) = on_a_lockable_repo("# *.psd lockable\n*.psd -lockable\nlockable text\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");
        server.without_lfs();

        assert_eq!(lfs_lines(&m, &server), Vec::<String>::new());
    }

    #[test]
    fn a_repo_git_cant_read_gets_no_lfs_lock_checks() {
        let (m, repo) = on_a_lockable_repo("*.psd lockable\n");
        std::fs::remove_dir_all(repo.join(".git")).unwrap();
        let server = crate::lfs_lock::fake::FakeLfs::new("o");

        assert_eq!(lfs_lines(&m, &server), Vec::<String>::new());
    }

    #[test]
    fn a_lockable_repo_where_the_lock_server_answers_passes() {
        let (m, repo) = on_a_lockable_repo("*.psd lockable\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");

        assert_eq!(
            lfs_lines(&m, &server),
            [format!(
                "ok herd h LFS locks: git lfs locks answers in {}; fix: -",
                repo.display()
            )]
        );
    }

    #[test]
    fn a_lockable_repo_without_git_lfs_fails() {
        let (m, repo) = on_a_lockable_repo("*.psd lockable\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");
        server.without_lfs();

        assert_eq!(
            lfs_lines(&m, &server),
            [format!(
                "failure herd h LFS locks: {} marks files lockable, but git-lfs isn't \
                 installed: git: 'lfs' is not a git command; fix: install git-lfs \
                 (https://git-lfs.com), then loopherd doctor",
                repo.display()
            )]
        );
    }

    #[test]
    fn a_lockable_repo_whose_lock_server_doesnt_answer_fails() {
        let (m, repo) = on_a_lockable_repo("*.psd lockable\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");
        server.unreachable();

        assert_eq!(
            lfs_lines(&m, &server),
            [format!(
                "failure herd h LFS locks: git lfs locks --limit 1 doesn't answer in {}: \
                 Error while retrieving locks: connection refused; fix: run git lfs locks \
                 --limit 1 there and fix its remote or credentials",
                repo.display()
            )]
        );
        assert!(!server.calls().contains(&"ours".to_string()));
    }

    #[test]
    fn locksverify_off_is_warned() {
        let (m, repo) = on_a_lockable_repo("*.psd lockable\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");
        server.set_verify("lfs.locksverify", false);
        server.set_verify("lfs.https://host/o/r.git/info/lfs.locksverify", true);

        assert_eq!(
            lfs_lines(&m, &server),
            [
                format!(
                    "ok herd h LFS locks: git lfs locks answers in {}; fix: -",
                    repo.display()
                ),
                format!(
                    "warning herd h LFS locks: lfs.locksverify is false in {}, so a push \
                     over another user's lock isn't stopped; fix: git -C {} config --unset \
                     lfs.locksverify",
                    repo.display(),
                    repo.display()
                ),
            ]
        );
    }

    #[test]
    fn a_lock_of_this_user_with_no_ledger_entry_is_warned_of_and_left() {
        let (m, repo) = on_a_lockable_repo("*.psd lockable\n");
        let server = crate::lfs_lock::fake::FakeLfs::new("o");
        crate::lfs_lock::LockServer::lock(&server.as_user("me"), "a.psd").unwrap();

        let lines = lfs_lines(&m, &server);

        assert_eq!(
            lines[1..],
            [format!(
                "warning herd h LFS locks: LFS lock L1 on a.psd, taken 2026-12-17T10:00:01Z, \
                 is this git user's with no ledger entry: it may be yours from another herd \
                 or machine; fix: loopherd won't unlock it; if it's no longer wanted, ask \
                 whoever took it, or run git -C {} lfs unlock --id L1",
                repo.display()
            )]
        );
        assert_eq!(server.locks().len(), 1);
        assert!(!server.calls().iter().any(|c| c.starts_with("unlock")));
    }

    /// The loopherd rulesets each repo has, or why they couldn't be read.
    struct FakeRulesets(Vec<(PathBuf, std::result::Result<Vec<Value>, String>)>);

    impl Rulesets for FakeRulesets {
        fn loopherd_rulesets(&self, repo: &Path) -> Result<Vec<Value>> {
            match self.0.iter().find(|(r, _)| r == repo) {
                Some((_, Ok(found))) => Ok(found.clone()),
                Some((_, Err(e))) => anyhow::bail!("{e}"),
                None => panic!("looked up {}", repo.display()),
            }
        }
    }

    /// Herds named by `leads` (herd, `[lead]` lines) all on one repo.
    fn on_one_repo(leads: &[(&str, &str)]) -> (Machine, PathBuf) {
        let m = machine(&ALL);
        let repo = m.dir.path().join("repos/shared");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        for (herd, lead) in leads {
            m.herd_file(
                herd,
                &format!(
                    "repo = {:?}\n[lead]\nprompt = \"go\"\n{lead}\n",
                    repo.to_str().unwrap()
                ),
            );
        }
        (m, repo)
    }

    fn ruleset_lines(m: &Machine, only: Option<&str>, rules: &FakeRulesets) -> Vec<String> {
        ruleset_checks(m.paths(), only, rules)
            .iter()
            .map(|c| {
                format!(
                    "{} {}: {}; fix: {}",
                    serde_json::to_value(c.status).unwrap().as_str().unwrap(),
                    c.name,
                    c.detail,
                    c.fix.as_deref().unwrap_or("-")
                )
            })
            .collect()
    }

    const CREDENTIALS: &str = "merge_guard = \"credentials\"";

    /// What each token is refused and whose it is, or why that couldn't be asked.
    struct FakeTokenReads {
        refused: std::result::Result<Vec<String>, String>,
        login: std::result::Result<&'static str, &'static str>,
    }

    /// A token of acme's that GitHub refuses `refused`.
    fn token_refused(refused: std::result::Result<Vec<String>, String>) -> FakeTokenReads {
        FakeTokenReads {
            refused,
            login: Ok("acme"),
        }
    }

    impl TokenReads for FakeTokenReads {
        fn refused(&self, _: &Path, token: &Path) -> Result<Vec<String>> {
            assert_eq!(std::fs::read_to_string(token).unwrap(), "github_pat_1");
            self.refused.clone().map_err(|e| anyhow::anyhow!("{e}"))
        }

        fn login(&self, token: &Path) -> Result<String> {
            assert_eq!(std::fs::read_to_string(token).unwrap(), "github_pat_1");
            (self.login.map(str::to_string)).map_err(|e| anyhow::anyhow!("{e}"))
        }
    }

    fn token_lines(m: &Machine, reads: &FakeTokenReads) -> Vec<String> {
        token_checks(m.paths(), None, reads)
            .iter()
            .map(|c| {
                format!(
                    "{} {}: {}; fix: {}",
                    serde_json::to_value(c.status).unwrap().as_str().unwrap(),
                    c.name,
                    c.detail,
                    c.fix.as_deref().unwrap_or("-")
                )
            })
            .collect()
    }

    fn with_token(m: &Machine, herd: &str) {
        let token = crate::credentials::files(m.paths(), herd).token;
        std::fs::create_dir_all(token.parent().unwrap()).unwrap();
        std::fs::write(token, "github_pat_1").unwrap();
    }

    #[test]
    fn a_credentials_token_refused_the_reads_land_needs_is_warned() {
        let (m, _) = on_one_repo(&[("h", CREDENTIALS)]);
        with_token(&m, "h");
        let refused = token_refused(Ok(vec!["Actions".into(), "Commit statuses".into()]));

        assert_eq!(
            token_lines(&m, &refused),
            [
                "warning herd h token: GitHub refuses its token Actions and Commit statuses, so \
              loopherd land can't read a PR's checks; fix: edit the token at \
              https://github.com/settings/personal-access-tokens to give it Actions: Read-only \
              and Commit statuses: Read-only, as loopherd merge-guard h says"
            ]
        );
        assert_eq!(
            token_lines(&m, &token_refused(Ok(vec![]))),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_token_whose_reads_can_t_be_asked_is_warned_and_only_credentials_herds_with_one_are_asked()
    {
        let (m, _) = on_one_repo(&[
            ("h", CREDENTIALS),
            ("k", CREDENTIALS),
            ("m", "merge = true"),
        ]);
        with_token(&m, "h");

        assert_eq!(
            token_lines(&m, &token_refused(Err("gh api: HTTP 502".into()))),
            [
                "warning herd h token: can't ask GitHub what its token reads: gh api: HTTP 502; \
              fix: check gh can reach the repo, then loopherd doctor"
            ]
        );
    }

    /// A credentials herd `h` with a stored token, whose file starts with `account`.
    fn credentials_herd_of(account: &str) -> Machine {
        let (m, repo) = on_one_repo(&[]);
        m.herd_file(
            "h",
            &format!(
                "repo = {:?}\n{account}\n[lead]\nprompt = \"go\"\n{CREDENTIALS}\n",
                repo.to_str().unwrap()
            ),
        );
        with_token(&m, "h");
        m
    }

    #[test]
    fn a_token_made_under_another_github_user_than_the_herds_account_is_warned() {
        let m = credentials_herd_of("gh_account = \"acme\"");
        let bobs = "warning herd h token account: its token acts as bob on GitHub, not as the \
                    herd's gh account acme, so what its members post there is bob's, and a claim \
                    check that counts only acme's claims ignores theirs; fix: make the token \
                    again, signed in to GitHub as acme, as loopherd merge-guard h says";
        let bob = |refused| FakeTokenReads {
            refused,
            login: Ok("bob"),
        };

        assert_eq!(token_lines(&m, &bob(Ok(vec![]))), [bobs]);
        assert_eq!(
            token_lines(&m, &bob(Err("gh api repos/o/r: HTTP 404".into()))),
            [
                "warning herd h token: can't ask GitHub what its token reads: gh api repos/o/r: \
                 HTTP 404; fix: check gh can reach the repo, then loopherd doctor",
                bobs
            ],
            "another user's token may not reach the repo at all"
        );
    }

    #[test]
    fn a_token_of_the_herds_account_in_any_case_or_of_a_herd_recording_none_passes() {
        let other_case = credentials_herd_of("gh_account = \"Acme\"");
        let unrecorded = credentials_herd_of("");

        for m in [other_case, unrecorded] {
            assert_eq!(
                token_lines(&m, &token_refused(Ok(vec![]))),
                Vec::<String>::new()
            );
        }
    }

    #[test]
    fn a_token_is_compared_with_the_account_this_joined_host_names_for_the_herd() {
        let m = credentials_herd_of("gh_account = \"bob\"");
        std::fs::write(
            m.paths().config_dir().join("config.toml"),
            "authority = \"https://desk.lan:7443\"\nhost = \"laptop\"\n[gh_accounts]\nh = \"acme\"\n",
        )
        .unwrap();

        assert_eq!(
            token_lines(&m, &token_refused(Ok(vec![]))),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_token_whose_login_cant_be_asked_is_warned_once() {
        let m = credentials_herd_of("gh_account = \"acme\"");
        let unasked = |refused| FakeTokenReads {
            refused,
            login: Err("gh api user: HTTP 502"),
        };

        assert_eq!(
            token_lines(&m, &unasked(Ok(vec![]))),
            [
                "warning herd h token account: can't ask GitHub whose its token is: gh api user: \
                 HTTP 502; fix: check gh can reach GitHub, then loopherd doctor"
            ]
        );
        assert_eq!(
            token_lines(&m, &unasked(Err("gh api: HTTP 502".into()))),
            [
                "warning herd h token: can't ask GitHub what its token reads: gh api: HTTP 502; \
                 fix: check gh can reach the repo, then loopherd doctor"
            ]
        );
    }

    #[test]
    fn rulesets_are_read_only_for_repos_a_credentials_lead_runs_on() {
        let (m, _) = on_one_repo(&[("h", ""), ("m", "merge = true")]);

        assert_eq!(
            ruleset_lines(&m, None, &FakeRulesets(vec![])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_credentials_lead_whose_rulesets_match_its_switches_passes() {
        for (rebase, force) in [("", false), ("rebase = true", true)] {
            let (m, repo) = on_one_repo(&[("h", &format!("{CREDENTIALS}\n{rebase}"))]);
            let found = vec![
                crate::merge_guard::default_branch_ruleset(),
                crate::merge_guard::force_push_ruleset(force),
            ];

            assert_eq!(
                ruleset_lines(&m, None, &FakeRulesets(vec![(repo, Ok(found))])),
                Vec::<String>::new(),
                "{rebase}"
            );
        }
    }

    #[test]
    fn a_credentials_lead_missing_a_ruleset_or_with_the_wrong_bypass_is_warned() {
        let (m, repo) = on_one_repo(&[("h", &format!("{CREDENTIALS}\nrebase = true"))]);
        let mut changed = crate::merge_guard::default_branch_ruleset();
        changed["rules"] = json!([{"type": "deletion"}]);
        let found = vec![changed, crate::merge_guard::force_push_ruleset(false)];

        assert_eq!(
            ruleset_lines(&m, None, &FakeRulesets(vec![(repo.clone(), Ok(found))])),
            [
                format!(
                    "warning herd h rulesets: {} has no ruleset loopherd: default branch as \
                     loopherd merge-guard makes it, so nothing on GitHub stops a push to the \
                     default branch; fix: loopherd merge-guard h",
                    repo.display()
                ),
                "warning herd h rulesets: rebase is on, but loopherd: no force-push stops \
                 deploy keys too, so its lead can't force-push; fix: loopherd merge-guard h"
                    .to_string(),
            ]
        );

        let (m, repo) = on_one_repo(&[("h", CREDENTIALS)]);
        let found = vec![
            crate::merge_guard::default_branch_ruleset(),
            crate::merge_guard::force_push_ruleset(true),
        ];
        assert_eq!(
            ruleset_lines(&m, None, &FakeRulesets(vec![(repo, Ok(found))])),
            [
                "warning herd h rulesets: rebase is off, but loopherd: no force-push lets deploy \
              keys force-push; fix: loopherd merge-guard h"
            ]
        );
    }

    #[test]
    fn herds_on_one_repo_that_need_different_rulesets_are_warned() {
        let (m, repo) = on_one_repo(&[
            ("a", CREDENTIALS),
            ("b", &format!("{CREDENTIALS}\nrebase = true")),
            ("c", "merge = true"),
            ("d", "rebase = true"),
        ]);
        let found = vec![
            crate::merge_guard::default_branch_ruleset(),
            crate::merge_guard::force_push_ruleset(false),
        ];
        let rules = FakeRulesets(vec![(repo.clone(), Ok(found))]);
        let shared = repo.display();

        assert_eq!(
            ruleset_lines(&m, None, &rules),
            [
                "warning herd b rulesets: rebase is on, but loopherd: no force-push stops \
                 deploy keys too, so its lead can't force-push; fix: loopherd merge-guard b"
                    .to_string(),
                format!(
                    "warning herd b rulesets: herds a and b both run on {shared} but need \
                     different force-push bypasses (rebase off in a, on in b), and one ruleset \
                     can't enforce both; fix: give them the same rebase"
                ),
                format!(
                    "warning herd c rulesets: its lead has merge on, but loopherd: default branch \
                     on {shared} stops its merges; fix: loopherd herd set c lead.merge false, or \
                     run herd c on a repo of its own"
                ),
                format!(
                    "warning herd d rulesets: rebase is on, but loopherd: no force-push on \
                     {shared} stops its force-pushes, made with your credentials; fix: \
                     loopherd herd set d lead.rebase false, or run herd d on a repo of its own"
                ),
            ]
        );
        assert_eq!(
            ruleset_lines(&m, Some("c"), &rules),
            [format!(
                "warning herd c rulesets: its lead has merge on, but loopherd: default branch \
                 on {shared} stops its merges; fix: loopherd herd set c lead.merge false, or \
                 run herd c on a repo of its own"
            )]
        );
    }

    #[test]
    fn rulesets_that_cant_be_read_are_warned_once_per_repo() {
        let (m, repo) = on_one_repo(&[("a", CREDENTIALS), ("b", CREDENTIALS)]);
        let rules = FakeRulesets(vec![(repo.clone(), Err("gh api: HTTP 404".into()))]);

        assert_eq!(
            ruleset_lines(&m, None, &rules),
            [format!(
                "warning herds a, b rulesets: can't read the rulesets of {}: gh api: HTTP 404; \
                 fix: check gh can reach the repo, then loopherd doctor",
                repo.display()
            )]
        );
    }

    #[test]
    fn on_native_windows_a_credentials_herd_gets_no_ruleset_or_token_advice() {
        let (mut m, repo) = on_one_repo(&[("h", CREDENTIALS), ("m", "merge = true")]);
        on_windows(&mut m);
        with_token(&m, "h");
        let found = vec![crate::merge_guard::default_branch_ruleset()];

        assert_eq!(
            ruleset_lines(&m, None, &FakeRulesets(vec![(repo.clone(), Ok(found))])),
            [format!(
                "warning herd m rulesets: its lead has merge on, but loopherd: default branch \
                 on {} stops its merges; fix: loopherd herd set m lead.merge false, or run herd \
                 m on a repo of its own",
                repo.display()
            )]
        );
        let refused = token_refused(Ok(vec!["Actions".into()]));
        assert_eq!(token_lines(&m, &refused), Vec::<String>::new());
    }

    #[test]
    fn a_herd_file_is_checked_without_running_its_commands() {
        let m = machine(&ALL);
        let repo = m.herd("q");
        let ran = m.dir.path().join("ran");
        m.herd_file(
            "q",
            &format!(
                "repo = {:?}\n[template.w]\nparams = []\nprompt = \"go\"\n[queue]\nmax = 1\ntemplate = \"w\"\nsource = \"touch {}\"\nbacklog = \"touch {}\"\n",
                repo.to_str().unwrap(),
                ran.display(),
                ran.display()
            ),
        );
        let (_, code) = run(&m, &herdr());
        assert!(!ran.exists());
        assert_eq!(code, 0, "{:?}", problems(&m, &herdr()));
    }

    #[test]
    fn a_herd_repo_that_is_missing_or_not_a_git_repo_fails() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        std::fs::remove_dir(repo.join(".git")).unwrap();
        let fix = "fix: loopherd herd set h repo '\"<path>\"'";
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h repo: {} is not a git repo; {fix}",
                repo.display()
            )]
        );
        std::fs::remove_dir(&repo).unwrap();
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h repo: {} is missing; {fix}",
                repo.display()
            )]
        );
    }

    #[test]
    fn a_repo_given_from_home_is_expanded() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        std::fs::write(
            m.paths().herds_dir().join("h.toml"),
            "repo = \"~/repos/h\"\n",
        )
        .unwrap();
        let checks = m.checks(None, &herdr()).unwrap();
        let check = checks.iter().find(|c| c.name == "herd h repo").unwrap();
        assert_eq!(
            (check.status, &check.detail),
            (Status::Ok, &repo.display().to_string())
        );
    }

    #[test]
    fn an_unparseable_ledger_fails_naming_it() {
        let m = machine(&ALL);
        std::fs::create_dir_all(m.state()).unwrap();
        std::fs::write(m.state().join("ledger.json"), "{ nope").unwrap();
        let problems = problems(&m, &herdr());
        let ledger = m.state().join("ledger.json");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!(
                "failure ledger: parse ledger {}: ",
                ledger.display()
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn an_unparseable_pause_file_fails_naming_it() {
        let m = machine(&ALL);
        m.herd("h");
        let paused = &m.paths().paused;
        std::fs::create_dir_all(paused).unwrap();
        std::fs::write(paused.join("h"), "{ nope").unwrap();
        let problems = problems(&m, &herdr());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!(
                "failure pause h: parse {}: ",
                paused.join("h").display()
            )),
            "{problems:?}"
        );
        assert!(
            problems[0]
                .ends_with("fix: loopherd pause h to rewrite it, or loopherd resume h to lift it"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_mailbox_with_a_bad_line_fails_naming_it() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let reports = m.state().join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(reports.join("a.jsonl"), "nope\nnope either\n").unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let mailbox = reports.join("a.jsonl");
        assert!(
            problems[0].starts_with(&format!(
                "failure mailbox a: skipped a bad line in {}: ",
                mailbox.display()
            )),
            "{problems:?}"
        );
        assert!(
            problems[0].contains("(and 1 more bad lines)"),
            "{problems:?}"
        );
    }

    #[test]
    fn verbose_shows_each_open_members_window_and_its_source() {
        use crate::context::{Window, WindowFrom};
        use crate::report::{Body, Entry, Stop};
        let m = machine(&ALL);
        let herdr = herdr()
            .with_live_agent(Some("a"), None, "w1:p1")
            .with_live_agent(Some("b"), None, "w1:p2");
        let mut retired = member("old", "h", "w1:p3", None);
        retired.retired = true;
        m.ledger(&[
            member("a", "h", "w1:p1", None),
            member("b", "h", "w1:p2", None),
            retired,
        ]);
        let reports = m.state().join("reports");
        let stop = |window| {
            let stop = Stop {
                background: crate::report::Tally::Known(Default::default()),
                crons: crate::report::Tally::Known(0),
                error: None,
                session: None,
                context: None,
                limit: None,
                window,
            };
            Entry::new(std::time::SystemTime::now(), Body::Stop(stop))
        };
        let opus = Window {
            tokens: 1_000_000,
            from: WindowFrom::Model("claude-opus-5-5".into()),
        };
        let unknown = Window {
            tokens: 200_000,
            from: WindowFrom::UnknownModel("claude-mystery-9".into()),
        };
        let own = Window {
            tokens: 500_000,
            from: WindowFrom::ModelConfig("claude-mystery-9".into()),
        };
        FileMailboxes::at(&reports)
            .append("a", &stop(Some(unknown)))
            .unwrap();
        FileMailboxes::at(&reports)
            .append("a", &stop(Some(opus.clone())))
            .unwrap();
        FileMailboxes::at(&reports)
            .append("b", &stop(Some(own)))
            .unwrap();
        FileMailboxes::at(&reports)
            .append("old", &stop(Some(opus)))
            .unwrap();
        let checks = m.checks(None, &herdr).unwrap();
        let shown: Vec<_> = text(&checks, true)
            .lines()
            .filter(|l| l.contains("context window"))
            .map(String::from)
            .collect();
        assert_eq!(
            shown,
            [
                "ok context window a: 1000000 from its model claude-opus-5-5",
                "ok context window b: 500000 from config.toml's context_windows.claude-mystery-9",
            ]
        );
    }

    #[test]
    fn a_percentage_limit_grown_by_a_newly_known_model_warns_until_pinned_in_tokens() {
        use crate::context::{Window, WindowFrom};
        use crate::report::{Body, Entry, Stop};
        let model = || "claude-opus-5-6".to_string();
        for from in [
            WindowFrom::Model(model()),
            WindowFrom::UnknownModel(model()),
        ] {
            let m = machine(&ALL);
            let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
            m.herd("h");
            m.ledger(&[member("a", "h", "w1:p1", None)]);
            let stop = Stop {
                background: crate::report::Tally::Known(Default::default()),
                crons: crate::report::Tally::Known(0),
                error: None,
                session: None,
                context: None,
                limit: None,
                window: Some(Window {
                    tokens: 1_000_000,
                    from,
                }),
            };
            FileMailboxes::at(&m.state().join("reports"))
                .append(
                    "a",
                    &Entry::new(std::time::SystemTime::now(), Body::Stop(stop)),
                )
                .unwrap();
            let warnings = |limit: &str| {
                let config =
                    format!("default_context_limit = {limit}\n[lead_defaults]\nmerge = false\n");
                std::fs::write(m.config(), config).unwrap();
                m.checks(None, &herdr)
                    .unwrap()
                    .into_iter()
                    .filter(|c| c.name == "context limit a")
                    .collect::<Vec<_>>()
            };

            let grown = warnings("\"65%\"");
            assert_eq!(grown.len(), 1);
            assert_eq!(grown[0].status, Status::Warning);
            for limit in ["650000", "130000"] {
                assert!(grown[0].detail.contains(limit), "{}", grown[0].detail);
            }
            let fix = grown[0].fix.as_deref().unwrap();
            assert!(
                fix.contains("`loopherd config set default_context_limit 130000`"),
                "{fix}"
            );
            assert!(warnings("130000").is_empty());
        }
    }

    #[test]
    fn a_member_whose_pane_is_gone_warns_naming_revive_or_retire() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("live"), None, "w1:p1");
        let mut retired = member("old", "h", "w1:p3", None);
        retired.retired = true;
        m.ledger(&[
            member("live", "h", "w1:p1", None),
            member("gone", "h", "w1:p2", None),
            retired,
        ]);
        assert_eq!(
            run(&m, &herdr),
            (
                "warning member gone: no live agent matches it (pane w1:p2) on /run/fake/herdr.sock; \
                 fix: loopherd revive --name gone, or loopherd retire gone\n\
                 doctor: 22 ok, 1 warnings, 0 failures\n"
                    .into(),
                0
            )
        );
    }

    #[test]
    fn a_member_live_in_its_pane_on_another_session_warns_of_the_mismatch_not_gone() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("lead"), Some("new"), "w1:p1");
        let mut lead = member("lead", "h", "w1:p1", None);
        lead.session_id = Some("old".into());
        m.ledger(&[lead]);
        let (out, _) = run(&m, &herdr);
        assert!(
            out.contains(
                "warning member lead: ledger session old differs from herdr's new in pane w1:p1; \
                 fix: set lead's session_id to new in the ledger by hand\n"
            ),
            "{out}"
        );
        assert!(!out.contains("no live agent matches"), "{out}");
    }

    #[test]
    fn a_member_hosted_elsewhere_is_not_looked_for_in_this_herdr() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("live"), None, "w1:p1");
        let mut away = member("away", "h", "w1:p2", None);
        away.host = Some("no-such-machine.invalid".into());
        m.ledger(&[member("live", "h", "w1:p1", None), away]);
        assert_eq!(
            run(&m, &herdr),
            ("doctor: 22 ok, 0 warnings, 0 failures\n".into(), 0)
        );
    }

    #[test]
    fn a_member_whose_session_continued_from_the_one_herdr_lists_is_live_and_an_unrelated_one_warns()
     {
        let m = machine(&ALL);
        let herdr = herdr()
            .with_live_agent(Some("grill"), Some("old"), "w1:p1")
            .with_live_agent(Some("other"), Some("stranger"), "w1:p2")
            .with_continuation("old", "new");
        let mut grill = member("grill", "h", "w1:p1", None);
        grill.session_id = Some("new".into());
        let mut other = member("other", "h", "w1:p2", None);
        other.session_id = Some("new-other".into());
        m.ledger(&[grill, other]);
        let lines = text(&m.checks(None, &herdr).unwrap(), true);
        assert!(!lines.contains("member grill"), "{lines}");
        assert!(lines.contains("warning member other: "), "{lines}");
        assert!(lines.contains("ok members: 1 live"), "{lines}");
    }

    #[test]
    fn members_on_another_socket_are_counted_in_one_line_not_checked() {
        let m = machine(&ALL);
        m.ledger(&[
            member("here", "h", "w1:p1", Some("/run/fake/herdr.sock")),
            member("dev1", "h", "w1:p2", Some("/run/dev.sock")),
            member("dev2", "h", "w1:p3", Some("/run/dev.sock")),
        ]);
        let checks = m.checks(None, &herdr()).unwrap();
        let lines = text(&checks, true);
        assert!(
            lines.contains("ok members elsewhere: 2 on another herdr socket, not checked\n"),
            "{lines}"
        );
        assert!(!lines.contains("member dev"), "{lines}");
        assert!(lines.contains("warning member here: "), "{lines}");
    }

    #[test]
    fn strays_are_not_reported() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("stray"), None, "w1:p9");
        assert_eq!(run(&m, &herdr).0, "doctor: 21 ok, 0 warnings, 0 failures\n");
    }

    #[test]
    fn an_unreached_herdr_skips_the_pane_checks() {
        let m = machine(&ALL);
        m.ledger(&[member("gone", "h", "w1:p2", None)]);
        let herdr = herdr();
        herdr.set_unreachable(true);
        assert_eq!(
            problems(&m, &herdr),
            ["failure herdr: no herdr server answers on /run/fake/herdr.sock; fix: herdr"]
        );
    }

    #[test]
    fn a_herd_limits_herd_file_repo_and_state_checks_to_it() {
        let m = machine(&ALL);
        m.herd("h");
        m.herd_file("other", "colour = 1\n");
        m.ledger(&[
            member("a", "h", "w1:p1", None),
            member("b", "other", "w1:p2", None),
        ]);
        let paused = &m.paths().paused;
        std::fs::create_dir_all(paused).unwrap();
        std::fs::write(paused.join("other"), "{ nope").unwrap();
        std::fs::write(m.config(), "colour = 1\n").unwrap();
        let names = |herd| -> Vec<String> {
            problems_on(&m, Some(herd), &herdr())
                .iter()
                .filter(|p| p.starts_with("failure ") || p.starts_with("warning "))
                .map(|p| p.split(':').next().unwrap().to_string())
                .collect()
        };
        assert_eq!(names("h"), ["failure config", "warning member a"]);
        std::fs::write(m.config(), CONFIG).unwrap();
        assert_eq!(
            names("other"),
            [
                "failure herd other",
                "failure pause other",
                "warning member b"
            ]
        );
    }

    #[test]
    fn an_unknown_herd_is_an_error() {
        let m = machine(&ALL);
        m.herd("h");
        let err = m.checks(Some("nope"), &herdr()).unwrap_err();
        assert!(format!("{err:#}").contains("nope.toml"), "{err:#}");
    }

    #[test]
    fn config_and_state_that_cannot_be_found_warn_and_the_rest_still_runs() {
        let mut m = machine(&ALL);
        m.setup = Err(crate::dirs::Unset::Home.into());
        assert_eq!(
            run(&m, &herdr()),
            (
                "warning config and state: not checked: HOME is not set; \
                 fix: set HOME\n\
                 doctor: 16 ok, 1 warnings, 0 failures\n"
                    .into(),
                0
            )
        );
        assert!(m.checks(Some("h"), &herdr()).is_err());
    }

    #[test]
    fn a_config_dir_that_cannot_be_found_lists_its_variables_once() {
        let mut m = machine(&ALL);
        m.setup = Err(crate::dirs::Unset::Config.into());
        let (out, _) = run(&m, &herdr());
        assert_eq!(
            out.lines().next().unwrap(),
            format!(
                "warning config and state: not checked: no config dir; fix: {}",
                crate::dirs::Unset::Config.fix()
            )
        );
    }

    #[test]
    fn an_unparseable_pause_of_a_herd_without_a_file_names_only_resume() {
        let m = machine(&ALL);
        let paused = &m.paths().paused;
        std::fs::create_dir_all(paused).unwrap();
        std::fs::write(paused.join("ghost"), "{ nope").unwrap();
        let problems = problems(&m, &herdr());
        assert!(
            problems[0].ends_with("; fix: loopherd resume ghost"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_herd_repo_that_is_a_file_fails() {
        let m = machine(&ALL);
        let repo = m.herd("h");
        std::fs::remove_dir_all(&repo).unwrap();
        std::fs::write(&repo, "").unwrap();
        assert_eq!(
            problems(&m, &herdr()),
            [format!(
                "failure herd h repo: {} is not a directory; fix: loopherd herd set h repo '\"<path>\"'",
                repo.display()
            )]
        );
    }

    #[test]
    fn with_herdrs_socket_unknown_members_recorded_on_a_socket_are_counted_not_checked() {
        let m = machine(&ALL);
        m.ledger(&[member("dev", "h", "w1:p2", Some("/run/dev.sock"))]);
        let mut herdr = herdr();
        herdr.server = Some(Server::Running {
            socket: None,
            version: Some(MIN_HERDR.into()),
        });
        let checks = m.checks(None, &herdr).unwrap();
        let lines = text(&checks, true);
        assert!(
            lines.contains("ok members elsewhere: 1 on another herdr socket, not checked\n"),
            "{lines}"
        );
        assert!(!lines.contains("warning member"), "{lines}");
    }

    #[test]
    fn a_notify_table_that_sends_nothing_warns_as_herds_does() {
        let m = machine(&ALL);
        let config = m.config();
        std::fs::write(
            &config,
            format!("{CONFIG}[notify]\nenabled = true\nherdr = false\n"),
        )
        .unwrap();
        let problems = problems(&m, &herdr());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!(
                "warning notify: {}: [notify] is enabled with herdr = false, no command and no pane_label, so nothing is sent; ",
                config.display()
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn self_restart_warns_without_the_prompt_hook_or_a_notify_that_sends_it() {
        let m = machine(&ALL);
        let config = m.config();
        let notify = "[notify]\nenabled = true\n";
        std::fs::write(
            &config,
            format!("{CONFIG}[shepherd]\nself_restart = true\n{notify}"),
        )
        .unwrap();
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());

        std::fs::write(
            &config,
            format!("{CONFIG}[shepherd]\nself_restart = true\n"),
        )
        .unwrap();
        let found = problems(&m, &herdr());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "warning self_restart: [shepherd] self_restart is on, but [notify] doesn't send self_restart"
            ),
            "{found:?}"
        );

        let m = machine(&ALL[..4]);
        std::fs::write(
            m.config(),
            format!("{CONFIG}[shepherd]\nself_restart = true\n{notify}"),
        )
        .unwrap();
        let found = problems(&m, &herdr());
        assert!(
            found.iter().any(|p| p.starts_with(
                "warning self_restart: [shepherd] self_restart is on, but loopherd's UserPromptSubmit hook isn't in"
            ) && p.ends_with("; fix: loopherd install-hook")),
            "{found:?}"
        );

        let m = machine(&ALL[..4]);
        std::fs::write(
            m.config(),
            format!("{CONFIG}[shepherd]\nself_restart = false\n"),
        )
        .unwrap();
        let found = problems(&m, &herdr());
        assert!(
            !found.iter().any(|p| p.contains("self_restart")),
            "{found:?}"
        );
    }

    #[test]
    fn a_running_lead_warns_when_notify_would_not_send_its_questions() {
        let lead = |name: &str, socket: Option<&str>| {
            let mut lead = member(name, "h", "w1:p1", socket);
            lead.role = Some(crate::ledger::Role::Lead);
            lead
        };
        let notify_warnings = |m: &Machine, herdr: &FakeHerdr| -> Vec<String> {
            problems(m, herdr)
                .into_iter()
                .filter(|p| p.starts_with("warning notify"))
                .collect()
        };
        let fix = |m: &Machine| {
            format!(
                "fix: set [notify] enabled = true with question in its kinds, in {}",
                m.config().display()
            )
        };

        let m = machine(&ALL);
        let mut retired = lead("lead-old", None);
        retired.retired = true;
        m.ledger(&[retired, member("w", "h", "w1:p2", None)]);
        assert_eq!(notify_warnings(&m, &herdr()), Vec::<String>::new());

        m.ledger(&[lead("lead-a", None)]);
        assert_eq!(
            notify_warnings(&m, &herdr()),
            [format!(
                "warning notify: lead lead-a is running, but [notify] is off, so its \
                 questions reach no one outside the shepherd's pane; {}",
                fix(&m)
            )]
        );

        let m = machine(&ALL);
        let config = m.config();
        m.ledger(&[
            lead("lead-a", None),
            lead("lead-b", None),
            lead("lead-dev", Some("/run/dev.sock")),
        ]);
        let mut here = herdr();
        here.socket = Some("/run/live.sock".into());
        let warned = |reason: &str| {
            [format!(
                "warning notify: leads lead-a, lead-b are running, but {reason}, so their \
                 questions reach no one outside the shepherd's pane; {}",
                fix(&m)
            )]
        };

        assert_eq!(notify_warnings(&m, &here), warned("[notify] is off"));

        let mut socketless = herdr();
        socketless.socket = None;
        assert_eq!(notify_warnings(&m, &socketless), warned("[notify] is off"));

        let unreachable = herdr();
        unreachable.set_unreachable(true);
        assert_eq!(notify_warnings(&m, &unreachable), warned("[notify] is off"));

        std::fs::write(&config, format!("{CONFIG}[notify]\nenabled = false\n")).unwrap();
        assert_eq!(notify_warnings(&m, &here), warned("[notify] is off"));

        std::fs::write(
            &config,
            format!("{CONFIG}[notify]\nenabled = true\nkinds = ['blocked']\n"),
        )
        .unwrap();
        assert_eq!(
            notify_warnings(&m, &here),
            warned("[notify] kinds leaves out question")
        );

        std::fs::write(
            &config,
            format!("{CONFIG}[notify]\nenabled = true\nkinds = ['question']\n"),
        )
        .unwrap();
        assert_eq!(notify_warnings(&m, &here), Vec::<String>::new());

        std::fs::write(&config, format!("{CONFIG}[notify]\nenabled = true\n")).unwrap();
        assert_eq!(notify_warnings(&m, &here), Vec::<String>::new());
    }

    #[test]
    fn a_lead_on_this_herdrs_socket_warns_only_when_that_socket_is_known() {
        let mut lead = member("lead-live", "h", "w1:p1", Some("/run/live.sock"));
        lead.role = Some(crate::ledger::Role::Lead);
        let m = machine(&ALL);
        m.ledger(&[lead]);
        let notify_warnings = |herdr: &FakeHerdr| -> Vec<String> {
            problems(&m, herdr)
                .into_iter()
                .filter(|p| p.starts_with("warning notify"))
                .map(|p| p.split(';').next().unwrap().to_string())
                .collect()
        };
        let warned = [
            "warning notify: lead lead-live is running, but [notify] is off, so its \
                       questions reach no one outside the shepherd's pane"
                .to_string(),
        ];

        let mut here = herdr();
        here.socket = Some("/run/live.sock".into());
        assert_eq!(notify_warnings(&here), warned);

        let mut wedged = herdr();
        wedged.server = Some(Server::NoAnswer {
            socket: Some("/run/live.sock".into()),
        });
        assert_eq!(notify_warnings(&wedged), warned);

        let mut socketless = herdr();
        socketless.socket = None;
        assert_eq!(notify_warnings(&socketless), Vec::<String>::new());

        let mut wedged_unknown = herdr();
        wedged_unknown.server = Some(Server::NoAnswer { socket: None });
        assert_eq!(notify_warnings(&wedged_unknown), Vec::<String>::new());

        let mut stopped = herdr();
        stopped.socket = Some("/run/live.sock".into());
        stopped.set_unreachable(true);
        assert_eq!(notify_warnings(&stopped), Vec::<String>::new());
    }

    #[test]
    fn a_wedged_herdr_checks_brokers_only_for_leads_on_its_own_socket() {
        let lead = |name: &str, socket: &str| {
            let mut lead = member(name, "h", "w1:p1", Some(socket));
            lead.role = Some(crate::ledger::Role::Lead);
            lead
        };
        let m = machine(&ALL);
        m.ledger(&[
            lead("lead-here", "/run/live.sock"),
            lead("lead-there", "/run/other.sock"),
        ]);
        let mut wedged = herdr();
        wedged.server = Some(Server::NoAnswer {
            socket: Some("/run/live.sock".into()),
        });

        let brokers: Vec<String> = problems(&m, &wedged)
            .into_iter()
            .filter(|p| is_broker_check(p))
            .collect();

        assert_eq!(
            brokers,
            [
                "failure broker lead-here: no broker is running for lead-here, so its \
                 loopherd commands fail; fix: loopherd revive --name lead-here"
            ]
        );
    }

    #[test]
    fn self_restart_on_by_default_warns_only_about_the_prompt_hook() {
        let m = machine(&ALL);
        std::fs::write(m.config(), CONFIG).unwrap();
        assert_eq!(problems(&m, &herdr()), Vec::<String>::new());

        let m = machine(&ALL[..4]);
        std::fs::write(m.config(), CONFIG).unwrap();
        let found: Vec<String> = problems(&m, &herdr())
            .into_iter()
            .filter(|p| p.contains("self_restart"))
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "warning self_restart: [shepherd] self_restart is on, but loopherd's UserPromptSubmit hook isn't in"
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_herds_dir_that_cannot_be_read_fails() {
        let m = machine(&ALL);
        std::fs::write(m.paths().herds_dir(), "").unwrap();
        let problems = problems(&m, &herdr());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!(
                "failure herd files: read {}: ",
                m.paths().herds_dir().display()
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn a_pause_dir_that_cannot_be_read_fails() {
        let m = machine(&ALL);
        std::fs::create_dir_all(m.state()).unwrap();
        std::fs::write(&m.paths().paused, "").unwrap();
        let problems = problems(&m, &herdr());
        let paused = m.paths().paused.display();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!("failure pause files: read {paused}: ")),
            "{problems:?}"
        );
        assert!(
            problems[0].ends_with(&format!("; fix: fix {paused} by hand")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_mailbox_that_isnt_a_plain_file_fails_asking_to_remove_or_replace_it() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let mailbox = m.state().join("reports/a/mailbox.jsonl");
        std::fs::create_dir_all(&mailbox).unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("failure mailbox a: "),
            "{problems:?}"
        );
        assert!(
            problems[0].ends_with(&format!(
                "; fix: remove or replace {} with a plain file",
                mailbox.display()
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn a_symlinked_mailbox_fails_asking_to_remove_or_replace_it() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let mailbox = m.state().join("reports/a/mailbox.jsonl");
        std::fs::create_dir_all(mailbox.parent().unwrap()).unwrap();
        let target = m.state().join("elsewhere.jsonl");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, &mailbox).unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].ends_with(&format!(
                "isn't a plain file; fix: remove or replace {} with a plain file",
                mailbox.display()
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn a_mailbox_without_read_access_fails_asking_to_make_it_readable() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads a mode 000 file");
            return;
        }
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let mailbox = m.state().join("reports/a/mailbox.jsonl");
        std::fs::create_dir_all(mailbox.parent().unwrap()).unwrap();
        std::fs::write(&mailbox, "").unwrap();
        std::fs::set_permissions(&mailbox, std::fs::Permissions::from_mode(0o000)).unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].ends_with(&format!("; fix: make {} readable", mailbox.display())),
            "{problems:?}"
        );
    }

    #[test]
    fn an_unreadable_flat_mailbox_beside_the_new_one_fails_asking_for_that_file() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let reports = m.state().join("reports");
        std::fs::create_dir_all(reports.join("a")).unwrap();
        std::fs::write(reports.join("a/mailbox.jsonl"), "").unwrap();
        let flat = reports.join("a.jsonl");
        std::fs::create_dir(&flat).unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!(
                "failure mailbox a: could not read {}: ",
                flat.display()
            )),
            "{problems:?}"
        );
        assert!(
            problems[0].ends_with(&format!(
                "; fix: remove or replace {} with a plain file",
                flat.display()
            )),
            "{problems:?}"
        );
    }

    #[test]
    fn an_unreadable_flat_mailbox_still_reports_the_new_ones_bad_lines() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let reports = m.state().join("reports");
        std::fs::create_dir_all(reports.join("a")).unwrap();
        std::fs::write(reports.join("a/mailbox.jsonl"), "nope\nnor this\n").unwrap();
        let flat = reports.join("a.jsonl");
        std::fs::create_dir(&flat).unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems[0].ends_with(&format!(
                "; fix: remove or replace {} with a plain file",
                flat.display()
            )),
            "{problems:?}"
        );
        assert!(
            problems[1].contains("(and 1 more bad lines)"),
            "{problems:?}"
        );
        assert!(
            problems[1].ends_with("; fix: fix the mailbox's bad lines by hand"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_mailbox_with_one_bad_line_names_it_without_a_count() {
        let m = machine(&ALL);
        let herdr = herdr().with_live_agent(Some("a"), None, "w1:p1");
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let reports = m.state().join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(reports.join("a.jsonl"), "nope\n").unwrap();
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with(&format!(
                "failure mailbox a: skipped a bad line in {}: ",
                reports.join("a.jsonl").display()
            )),
            "{problems:?}"
        );
        assert!(!problems[0].contains("more bad lines"), "{problems:?}");
        assert!(
            problems[0].ends_with("; fix: fix the mailbox's bad lines by hand"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_herdr_whose_agent_list_fails_fails_the_members_check() {
        let m = machine(&ALL);
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let herdr = herdr();
        herdr.set_malformed(true);
        let problems = problems(&m, &herdr);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("failure members: "), "{problems:?}");
        assert!(problems[0].contains("agent list"), "{problems:?}");
        assert!(
            problems[0].ends_with("; fix: restart herdr's server"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_herdr_that_wedges_listing_agents_fails_after_the_deadline() {
        let m = machine(&ALL);
        m.ledger(&[member("a", "h", "w1:p1", None)]);
        let mut herdr = herdr();
        let (_held, gate) = std::sync::mpsc::channel::<()>();
        herdr.agents_gate = Some(gate.into());
        let started = std::time::Instant::now();
        let problems = problems(&m, &herdr);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            problems,
            [
                "failure members: herdr didn't list its agents within 5s; fix: restart herdr's server"
            ]
        );
    }

    #[test]
    fn an_unparseable_ledger_still_reports_an_unparseable_pause() {
        let m = machine(&ALL);
        m.herd("h");
        std::fs::create_dir_all(&m.paths().paused).unwrap();
        std::fs::write(m.paths().paused.join("h"), "{ nope").unwrap();
        std::fs::write(m.state().join("ledger.json"), "{ nope").unwrap();
        let names: Vec<String> = problems(&m, &herdr())
            .iter()
            .map(|p| p.split(':').next().unwrap().to_string())
            .collect();
        assert_eq!(names, ["failure ledger", "failure pause h"]);
    }

    struct Herds {
        dir: tempfile::TempDir,
    }

    impl Herds {
        /// Herd files whose `[queue]` holds `queue`'s lines, each herd's repo a temp dir.
        fn with(herds: &[(&str, &str)]) -> Herds {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("herds")).unwrap();
            std::fs::create_dir_all(dir.path().join("repo")).unwrap();
            for (name, queue) in herds {
                let text = format!(
                    "repo = {:?}\n[template.t]\nparams = [\"n\"]\nprompt = \"go\"\n{queue}\n",
                    dir.path().join("repo")
                );
                std::fs::write(dir.path().join(format!("herds/{name}.toml")), text).unwrap();
            }
            Herds { dir }
        }

        fn paths(&self) -> crate::herd::Paths {
            crate::herd::Paths {
                home: self.dir.path().to_path_buf(),
                ..crate::herd::Paths::under(self.dir.path())
            }
        }

        fn run(&self, timeout: Duration) -> (String, i32) {
            self.run_on(None, timeout)
        }

        fn run_on(&self, herd: Option<&str>, timeout: Duration) -> (String, i32) {
            let checks = tracker_checks(&self.paths(), herd, timeout);
            (text(&checks, true), exit_code(&checks))
        }
    }

    fn queue(source: &str, backlog: Option<&str>) -> String {
        let backlog = backlog.map_or(String::new(), |b| format!("backlog = {b:?}\n"));
        format!("[queue]\ntemplate = \"t\"\nsource = {source:?}\n{backlog}max = 1")
    }

    #[test]
    fn a_herd_narrows_the_trackers_run_to_that_herd() {
        let ran = tempfile::tempdir().unwrap();
        let touch = |name: &str| format!("touch {}", ran.path().join(name).display());
        let herds = Herds::with(&[
            ("a", &queue(&touch("a-source"), Some(&touch("a-backlog")))),
            ("b", &queue(&touch("b-source"), Some(&touch("b-backlog")))),
        ]);
        assert_eq!(
            herds.run_on(Some("b"), TRACKER_TIMEOUT),
            (
                "ok b source: exit 0, 0 tasks\n\
                 ok b backlog: exit 0, 0 tasks\n\
                 doctor: 2 ok, 0 warnings, 0 failures\n"
                    .into(),
                0
            )
        );
        assert!(!ran.path().join("a-source").exists());
        assert!(!ran.path().join("a-backlog").exists());
        assert!(ran.path().join("b-backlog").exists());
    }

    #[test]
    fn trackers_report_each_exit_and_task_count_but_never_a_task() {
        let herds = Herds::with(&[
            (
                "a",
                &queue("printf 'LH-1\\n\\nLH-2\\n# note\\n'", Some("echo LH-3")),
            ),
            ("b", &queue("true", None)),
        ]);
        assert_eq!(
            herds.run(TRACKER_TIMEOUT),
            (
                "ok a source: exit 0, 2 tasks\n\
                 ok a backlog: exit 0, 1 tasks\n\
                 ok b source: exit 0, 0 tasks\n\
                 doctor: 3 ok, 0 warnings, 0 failures\n"
                    .into(),
                0
            )
        );
    }

    #[test]
    fn trackers_run_in_the_herds_repo() {
        let herds = Herds::with(&[("a", &queue("test -d ../herds && ls", None))]);
        std::fs::write(herds.dir.path().join("repo/task"), "").unwrap();
        assert_eq!(
            herds.run(TRACKER_TIMEOUT).0,
            "ok a source: exit 0, 1 tasks\ndoctor: 1 ok, 0 warnings, 0 failures\n"
        );
    }

    #[test]
    fn a_failing_tracker_fails_naming_the_herd_and_command() {
        let herds = Herds::with(&[(
            "a",
            &queue("echo LH-1; echo nope >&2; exit 3", Some("exit 4")),
        )]);
        let (out, code) = herds.run(TRACKER_TIMEOUT);
        assert_eq!(
            out,
            "failure a source: \"echo LH-1; echo nope >&2; exit 3\" failed (exit 3): nope; \
             fix: fix a's queue.source, e.g. loopherd herd set a queue.source <command>\n\
             failure a backlog: \"exit 4\" failed (exit 4); \
             fix: fix a's queue.backlog, e.g. loopherd herd set a queue.backlog <command>\n\
             doctor: 0 ok, 0 warnings, 2 failures\n"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_tracker_outliving_its_timeout_fails() {
        let herds = Herds::with(&[("a", &queue("sleep 5", None))]);
        let (out, code) = herds.run(Duration::from_millis(200));
        assert!(
            out.starts_with("failure a source: \"sleep 5\" timed out after 200ms; "),
            "{out}"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn a_paused_herd_runs_and_a_herd_without_a_queue_has_nothing_to_run() {
        let herds = Herds::with(&[("a", &queue("echo x", None)), ("b", "")]);
        let paths = herds.paths();
        std::fs::create_dir_all(&paths.paused).unwrap();
        std::fs::write(
            paths.paused.join("a"),
            r#"{"since":"2026-01-01T00:00:00Z","reason":null}"#,
        )
        .unwrap();
        assert!(matches!(
            crate::pause::FilePaused::new(&paths.paused).read("a"),
            crate::pause::Reading::Paused(_)
        ));
        assert_eq!(
            herds.run(TRACKER_TIMEOUT).0,
            "ok a source: exit 0, 1 tasks\ndoctor: 1 ok, 0 warnings, 0 failures\n"
        );
    }

    #[test]
    fn a_herd_file_that_does_not_load_fails_its_trackers() {
        let herds = Herds::with(&[("a", &queue("echo x", None))]);
        std::fs::write(herds.dir.path().join("herds/a.toml"), "repo = ").unwrap();
        let (out, code) = herds.run(TRACKER_TIMEOUT);
        assert!(out.starts_with("failure a trackers: herd: "), "{out}");
        assert_eq!(code, 1);
    }

    #[test]
    fn a_failing_trackers_stderr_shows_only_its_last_line_printable_and_cut() {
        let long = "x".repeat(300);
        let source = format!("printf 'first\\n\\033[31mred\\033[0m {long}\\n' >&2; exit 1");
        let herds = Herds::with(&[("a", &queue(&source, None))]);
        let (out, _) = herds.run(TRACKER_TIMEOUT);
        let (_, stderr) = out.split_once("failed (exit 1): ").unwrap();
        let (stderr, _) = stderr.split_once("; fix: ").unwrap();
        assert_eq!(stderr, format!("red {}…", "x".repeat(196)));
    }

    #[test]
    fn a_missing_repo_reports_nothing_and_runs_nothing() {
        let herds = Herds::with(&[("a", &queue("echo x", Some("echo y")))]);
        std::fs::remove_dir(herds.dir.path().join("repo")).unwrap();
        let (out, code) = herds.run(TRACKER_TIMEOUT);
        assert_eq!(out, "doctor: 0 ok, 0 warnings, 0 failures\n");
        assert_eq!(code, 0);
    }
}
